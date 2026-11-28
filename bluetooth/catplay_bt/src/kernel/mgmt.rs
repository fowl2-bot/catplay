use std::collections::VecDeque;
use std::io;
use std::os::fd::OwnedFd;
use std::time::Duration;

use macaddr::MacAddr6;
use tokio::io::unix::AsyncFd;
use tokio::time::timeout;

use crate::{MgmtEv, MgmtOp, MgmtStatus};

use super::socket;

pub const POWERED: u32 = 1;
pub const CONNECTABLE: u32 = 1 << 1;
pub const DISCOVERABLE: u32 = 1 << 3;
pub const BONDABLE: u32 = 1 << 4;
const DEADLINE: Duration = Duration::from_secs(4);
const MAX_EVENTS: usize = 64;

pub struct Event {
    kind: MgmtEv,
    index: u16,
    // May contain a link key. Keep packet contents out of diagnostics.
    pub data: Vec<u8>,
}

impl Event {
    fn decode(packet: &[u8]) -> io::Result<Self> {
        if packet.len() < 6 {
            return Err(invalid());
        }
        let kind = u16::from_le_bytes([packet[0], packet[1]]);
        let index = u16::from_le_bytes([packet[2], packet[3]]);
        let len = u16::from_le_bytes([packet[4], packet[5]]) as usize;
        if len != packet.len() - 6 {
            return Err(invalid());
        }
        Ok(Self {
            kind: kind.into(),
            index,
            data: packet[6..].to_vec(),
        })
    }

    pub fn kind(&self) -> MgmtEv {
        self.kind
    }

    fn response(&self, op: MgmtOp) -> io::Result<Option<MgmtStatus>> {
        if !matches!(self.kind, MgmtEv::CmdComplete | MgmtEv::CmdStatus) {
            return Ok(None);
        }
        let [low, high, status, ..] = self.data[..] else {
            return Err(invalid());
        };
        let status = MgmtStatus::from(status);
        if u16::from_le_bytes([low, high]) != op as u16 || (self.kind == MgmtEv::CmdStatus && status == MgmtStatus::Success) {
            return Ok(None);
        }
        Ok(Some(status))
    }
}

pub struct ControllerInfo {
    pub address: MacAddr6,
    pub settings: u32,
}

pub struct Management {
    fd: AsyncFd<OwnedFd>,
    pending: VecDeque<Event>,
    adapter: u16,
    read_buffer: Vec<u8>,
    poisoned: bool,
}

// Retain the exact kernel status inside io::Error. ErrorKind::Other also
// represents transport/protocol failures and must not be treated as a
// peer-specific MGMT command completion.
#[derive(Debug, thiserror::Error)]
#[error("Bluetooth management {op:?}: {status}")]
struct CommandFailure {
    op: MgmtOp,
    status: MgmtStatus,
}

pub(super) fn failed_with_status(error: &io::Error, op: MgmtOp, status: MgmtStatus) -> bool {
    error
        .get_ref()
        .and_then(|source| source.downcast_ref::<CommandFailure>())
        .is_some_and(|failure| failure.op == op && failure.status == status)
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid Bluetooth management packet")
}

pub fn parse_adapter(adapter: &str) -> io::Result<u16> {
    adapter
        .strip_prefix("hci")
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|index| *index != u16::MAX && adapter == format!("hci{index}"))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid Bluetooth adapter name"))
}

impl Management {
    pub fn new(adapter: u16) -> io::Result<Self> {
        Ok(Self {
            fd: socket::management()?,
            pending: VecDeque::new(),
            adapter,
            read_buffer: vec![0; 6 + u16::MAX as usize + 1],
            poisoned: false,
        })
    }

    #[cfg(test)]
    pub(super) fn from_test_fd(adapter: u16, fd: OwnedFd) -> io::Result<Self> {
        Ok(Self {
            fd: AsyncFd::new(fd)?,
            pending: VecDeque::new(),
            adapter,
            read_buffer: vec![0; 6 + u16::MAX as usize + 1],
            poisoned: false,
        })
    }

    async fn read(&mut self) -> io::Result<Event> {
        loop {
            let len = socket::read_packet(&self.fd, &mut self.read_buffer).await?;
            if len == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Bluetooth management socket closed"));
            }
            let event = Event::decode(&self.read_buffer[..len])?;
            if event.index == self.adapter {
                return Ok(event);
            }
        }
    }

    pub async fn event(&mut self) -> io::Result<Event> {
        if self.poisoned {
            return Err(io::Error::other("Bluetooth management connection must be reopened"));
        }
        match self.pending.pop_front() {
            Some(event) => Ok(event),
            None => self.read().await,
        }
    }

    async fn command_inner(&mut self, op: MgmtOp, payload: &[u8]) -> io::Result<(MgmtStatus, Vec<u8>)> {
        let mut bytes = Vec::with_capacity(6 + payload.len());
        bytes.extend_from_slice(&(op as u16).to_le_bytes());
        bytes.extend_from_slice(&self.adapter.to_le_bytes());
        bytes.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        bytes.extend_from_slice(payload);
        socket::write_packet(&self.fd, &bytes).await?;
        loop {
            let response = self.read().await?;
            if let Some(status) = response.response(op)? {
                return Ok((status, response.data[3..].to_vec()));
            }
            if matches!(response.kind, MgmtEv::CmdComplete | MgmtEv::CmdStatus) {
                continue;
            }
            if self.pending.len() == MAX_EVENTS {
                return Err(io::Error::other("Bluetooth management event queue full"));
            }
            self.pending.push_back(response);
        }
    }

    pub async fn command(&mut self, op: MgmtOp, payload: &[u8]) -> io::Result<Vec<u8>> {
        if self.poisoned {
            return Err(io::Error::other("Bluetooth management connection must be reopened"));
        }
        if payload.len() > u16::MAX as usize {
            return Err(invalid());
        }
        // Mark before awaiting: cancellation or a transport failure must not
        // allow a stale response to satisfy the next command.
        self.poisoned = true;
        let (status, data) = timeout(DEADLINE, self.command_inner(op, payload))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, format!("Bluetooth management {op:?} timed out")))??;
        self.poisoned = false;
        if status == MgmtStatus::Success {
            return Ok(data);
        }
        let kind = match status {
            MgmtStatus::NotConnected | MgmtStatus::NotPaired => io::ErrorKind::NotConnected,
            MgmtStatus::Busy => io::ErrorKind::WouldBlock,
            MgmtStatus::PermissionDenied => io::ErrorKind::PermissionDenied,
            MgmtStatus::NotSupported | MgmtStatus::UnknownCommand => io::ErrorKind::Unsupported,
            _ => io::ErrorKind::Other,
        };
        Err(io::Error::new(kind, CommandFailure { op, status }))
    }

    pub async fn set(&mut self, op: MgmtOp, enabled: bool) -> io::Result<()> {
        self.command(op, &[u8::from(enabled)]).await.map(drop)
    }

    pub async fn info(&mut self) -> io::Result<ControllerInfo> {
        let data = self.command(MgmtOp::ReadInfo, &[]).await?;
        if data.len() < 17 || data[..6] == [0; 6] {
            return Err(invalid());
        }
        Ok(ControllerInfo {
            address: socket::from_wire(data[..6].try_into().unwrap()),
            settings: u32::from_le_bytes(data[13..17].try_into().unwrap()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_status_success_is_followed_by_complete() {
        let event = Event::decode(&[2, 0, 1, 0, 3, 0, 5, 0, 0]).unwrap();
        assert_eq!(event.index, 1);
        assert!(event.response(MgmtOp::SetPowered).unwrap().is_none());
        let event = Event::decode(&[2, 0, 1, 0, 3, 0, 5, 0, 0x0a]).unwrap();
        assert_eq!(event.response(MgmtOp::SetPowered).unwrap(), Some(MgmtStatus::Busy));
        assert!(event.response(MgmtOp::SetBondable).unwrap().is_none());
        let event = Event::decode(&[1, 0, 1, 0, 3, 0, 5, 0, 0]).unwrap();
        assert_eq!(event.response(MgmtOp::SetPowered).unwrap(), Some(MgmtStatus::Success));
        assert!(Event::decode(&[1, 0, 1, 0, 7, 0, 5, 0, 0]).is_err());
    }
}
