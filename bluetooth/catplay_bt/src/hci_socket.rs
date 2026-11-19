use std::io::{self, Write};
use std::mem;
use std::os::unix::io::RawFd;

use crate::{AF_BLUETOOTH, BTPROTO_HCI, HCI_CHANNEL_CONTROL, MGMT_INDEX_NONE, MgmtEv, MgmtOp, MgmtStatus, SockAddrHci};

fn mgmt_reply_matches(request_opcode: u16, request_adapter: u16, reply_opcode: u16, reply_adapter: u16) -> bool {
    request_opcode == reply_opcode && request_adapter == reply_adapter
}

fn check_written_bytes(actual: usize, expected: usize) -> io::Result<()> {
    if actual == expected {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::WriteZero, "incomplete Bluetooth MGMT command write"))
    }
}

fn configure_mgmt_timeout(fd: RawFd) -> io::Result<()> {
    // A halted controller/BlueZ transition must not block runtime startup
    // indefinitely in a synchronous kernel MGMT read. Bound both directions.
    let timeout = libc::timeval { tv_sec: 5, tv_usec: 0 };
    for direction in [libc::SO_RCVTIMEO, libc::SO_SNDTIMEO] {
        let result = unsafe {
            libc::setsockopt(fd, libc::SOL_SOCKET, direction,
                &timeout as *const _ as *const libc::c_void,
                mem::size_of::<libc::timeval>() as libc::socklen_t)
        };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn send_mgmt_packet(fd: RawFd, opcode: u16, index: u16, payload: &[u8]) -> io::Result<()> {
    if payload.len() > u16::MAX as usize {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Bluetooth MGMT payload too long"));
    }
    let mut packet = Vec::with_capacity(6 + payload.len());
    packet.extend_from_slice(&opcode.to_le_bytes());
    packet.extend_from_slice(&index.to_le_bytes());
    packet.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    packet.extend_from_slice(payload);

    let written = unsafe { libc::write(fd, packet.as_ptr() as *const _, packet.len()) };
    if written < 0 {
        return Err(io::Error::last_os_error());
    }
    check_written_bytes(written as usize, packet.len())?;

    let mut buf = [0u8; 1024];
    // The control socket receives unsolicited events and other adapters'
    // replies. A continuous stream of those events can defeat SO_RCVTIMEO,
    // since the per-read timeout resets with every datagram. Bound the
    // number of events without completing our command before an error.
    const MAX_PENDING_EVENTS: usize = 128;
    let mut pending_events = 0usize;
    loop {
        let len = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut _, buf.len()) };
        if len < 0 {
            return Err(io::Error::last_os_error());
        }
        if len == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Bluetooth MGMT socket closed"));
        }

        if len < 6 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "mgmt header too short"));
        }

        let evt_opcode = u16::from_le_bytes([buf[0], buf[1]]);
        let evt_index = u16::from_le_bytes([buf[2], buf[3]]);
        let evt_len = u16::from_le_bytes([buf[4], buf[5]]) as usize;
        if (len as usize) < 6 + evt_len {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "mgmt payload too short"));
        }

        match MgmtEv::from(evt_opcode) {
            MgmtEv::CmdComplete => {
                if evt_len < 3 {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "mgmt cmd complete too short"));
                }

                let rsp_opcode = u16::from_le_bytes([buf[6], buf[7]]);
                let status = buf[8];
                if !mgmt_reply_matches(opcode, index, rsp_opcode, evt_index) {
                    pending_events += 1;
                    if pending_events >= MAX_PENDING_EVENTS {
                        return Err(io::Error::new(io::ErrorKind::TimedOut,
                            "Bluetooth MGMT command did not complete after event limit"));
                    }
                    continue;
                }
                if status != 0x00 {
                    return Err(io::Error::other(format!("MGMT failed (status={})", MgmtStatus::from(status))));
                }
                return Ok(());
            }

            MgmtEv::CmdStatus => {
                if evt_len < 3 {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "mgmt cmd status too short"));
                }

                let rsp_opcode = u16::from_le_bytes([buf[6], buf[7]]);
                let status = buf[8];
                if !mgmt_reply_matches(opcode, index, rsp_opcode, evt_index) {
                    pending_events += 1;
                    if pending_events >= MAX_PENDING_EVENTS {
                        return Err(io::Error::new(io::ErrorKind::TimedOut,
                            "Bluetooth MGMT command did not complete after event limit"));
                    }
                    continue;
                }
                if status == 0x00 {
                    // A successful Command Status does not finish the
                    // request: await its matching Command Complete event.
                    // Count even matching status-only events to prevent a
                    // controller stuck repeating them from looping forever.
                    pending_events += 1;
                    if pending_events >= MAX_PENDING_EVENTS {
                        return Err(io::Error::new(io::ErrorKind::TimedOut,
                            "Bluetooth MGMT command did not complete after event limit"));
                    }
                    continue;
                }
                return Err(io::Error::other(format!("MGMT failed early (status={})", MgmtStatus::from(status))));
            }
            _ => {
                pending_events += 1;
                if pending_events >= MAX_PENDING_EVENTS {
                    return Err(io::Error::new(io::ErrorKind::TimedOut,
                        "Bluetooth MGMT command did not complete after event limit"));
                }
                continue;
            }
        }
    }
}

pub fn uuid_string_to_mgmt_le_bytes(uuid: &str) -> Result<[u8; 16], String> {
    let hex: String = uuid.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 || !hex.as_bytes().iter().all(u8::is_ascii_hexdigit) {
        return Err("UUID must be 32 ASCII hex digits".into());
    }

    let mut bytes = [0u8; 16];
    for i in 0..16 {
        bytes[i] = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).map_err(|e| e.to_string())?;
    }

    bytes.reverse(); // little endian
    Ok(bytes)
}

/// Allows overriding EIR UUIDs and device class at runtime which otherwise - with modern BlueZ - lives in bluetoothd.conf.
pub struct HciSocket {
    fd: RawFd,
    adapter: u16,
}

impl HciSocket {
    /// `adapter` - for hci1, the value is `1`
    pub fn new(adapter: u16) -> io::Result<Self> {
        let fd = unsafe { libc::socket(AF_BLUETOOTH, libc::SOCK_RAW, BTPROTO_HCI) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }

        let addr = SockAddrHci {
            family: AF_BLUETOOTH as u16,
            dev: MGMT_INDEX_NONE,
            channel: HCI_CHANNEL_CONTROL,
        };

        let ret = unsafe {
            libc::bind(
                fd,
                &addr as *const SockAddrHci as *const libc::sockaddr,
                mem::size_of::<SockAddrHci>() as u32,
            )
        };

        if ret != 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(err);
        }

        if let Err(err) = configure_mgmt_timeout(fd) {
            unsafe { libc::close(fd) };
            return Err(err);
        }

        Ok(Self { fd, adapter })
    }

    /// Set HCI class 0x200408 = [0x20, 0x04, 0x00(forced by kernel)]
    pub fn set_class(&self, mut class: [u8; 2]) -> io::Result<()> {
        class.reverse(); // little endian
        send_mgmt_packet(self.fd, MgmtOp::SetDevClass as u16, self.adapter, &class)
    }

    /// Add EIR advertisement UUID
    pub fn add_uuid(&self, uuid: &str) -> io::Result<()> {
        let uuid_le = uuid_string_to_mgmt_le_bytes(uuid).map_err(|e| io::Error::other(format!("invalid uuid: {}", e)))?;
        let mut payload = uuid_le.to_vec();
        payload.push(0x00); // null terminator
        send_mgmt_packet(self.fd, MgmtOp::AddUuid as u16, self.adapter, &payload)
    }
}

impl Drop for HciSocket {
    fn drop(&mut self) {
        unsafe { libc::close(self.fd) };
    }
}

#[cfg(test)]
mod runtime_mgmt_error_tests {
    use super::*;

    fn run_fake_mgmt_responses(responses: Vec<Vec<u8>>) -> io::Result<()> {
        let mut pair = [-1; 2];
        assert_eq!(unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, pair.as_mut_ptr()) }, 0);
        configure_mgmt_timeout(pair[0]).unwrap();
        let peer = std::thread::spawn(move || {
            let mut request = [0u8; 64];
            let len = unsafe { libc::read(pair[1], request.as_mut_ptr() as *mut _, request.len()) };
            assert!(len >= 6);
            assert_eq!(&request[..4], &[0x09, 0x00, 0x02, 0x00]);
            for response in responses {
                let count = unsafe { libc::write(pair[1], response.as_ptr() as *const _, response.len()) };
                assert_eq!(count, response.len() as isize);
            }
            unsafe { libc::close(pair[1]); }
        });
        let result = send_mgmt_packet(pair[0], 9, 2, &[0x10]);
        unsafe { libc::close(pair[0]); }
        peer.join().unwrap();
        result
    }

    fn mgmt_complete(opcode: u16, adapter: u16, status: u8) -> Vec<u8> {
        let mut bytes = vec![1u8, 0]; // Command Complete event
        bytes.extend_from_slice(&adapter.to_le_bytes());
        bytes.extend_from_slice(&3u16.to_le_bytes());
        bytes.extend_from_slice(&opcode.to_le_bytes());
        bytes.push(status);
        bytes
    }

    #[test]
    fn socket_reply_filters_other_adapters_and_commands_before_success() {
        assert!(run_fake_mgmt_responses(vec![
            mgmt_complete(9, 1, 0),
            mgmt_complete(10, 2, 0),
            mgmt_complete(9, 2, 0),
        ]).is_ok());
    }

    #[test]
    fn socket_reply_rejects_nonzero_mgmt_status() {
        let error = run_fake_mgmt_responses(vec![mgmt_complete(9, 2, 0x14)]).unwrap_err();
        assert!(error.to_string().contains("Permission denied"));
    }

    #[test]
    fn unsolicited_mgmt_event_flood_is_bounded() {
        let unsolicited = vec![0xff, 0xff, 0, 0, 0, 0];
        let error = run_fake_mgmt_responses(vec![unsolicited; 128]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn repeated_mgmt_command_status_without_completion_is_bounded() {
        let mut packet = mgmt_complete(9, 2, 0);
        packet[0] = 2; // Command Status success (not Command Complete)
        let error = run_fake_mgmt_responses(vec![packet; 128]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn reply_must_match_command_and_adapter() {
        assert!(mgmt_reply_matches(0x10, 2, 0x10, 2));
        assert!(!mgmt_reply_matches(0x10, 2, 0x10, 1));
        assert!(!mgmt_reply_matches(0x10, 2, 0x0e, 2));
    }

    #[test]
    fn short_writes_are_errors_not_accepted_partial_commands() {
        assert!(check_written_bytes(25, 25).is_ok());
        assert_eq!(check_written_bytes(24, 25).unwrap_err().kind(), io::ErrorKind::WriteZero);
    }

    #[test]
    fn bad_multibyte_uuid_never_panics_at_byte_boundary() {
        for uuid in ["🔐🔐🔐🔐🔐🔐🔐🔐", "xx000000000000000000000000000000"] {
            assert!(uuid_string_to_mgmt_le_bytes(uuid).is_err());
        }
        let valid = uuid_string_to_mgmt_le_bytes("00000000-0000-1000-8000-00805f9b34fb").unwrap();
        assert_eq!(valid.len(), 16);
    }

    #[test]
    fn mgmt_timeout_is_installed_on_regular_local_socket() {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) }, 0);
        let result = configure_mgmt_timeout(fds[0]);
        unsafe { libc::close(fds[0]); libc::close(fds[1]) };
        assert!(result.is_ok());
    }
}
