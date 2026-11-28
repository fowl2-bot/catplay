//! Bluetooth SIG SDP wire format (Core Specification, Vol 3, Part B).
use std::io;

use crate::{IAP_CHANNEL, IAP_SERVER_UUID, IAP_V2_UUID};

pub const MTU: usize = 1024;
const PAGE: usize = 512;
const MAX_RESULT: usize = 8192;
const MAX_PAGES: usize = 32;
const BASE_UUID: [u8; 16] = [0, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0x80, 0x5f, 0x9b, 0x34, 0xfb];

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid Bluetooth SDP packet")
}

fn take<'a>(input: &mut &'a [u8], len: usize) -> io::Result<&'a [u8]> {
    let (head, tail) = input.split_at_checked(len).ok_or_else(invalid)?;
    *input = tail;
    Ok(head)
}

fn word(input: &mut &[u8]) -> io::Result<u16> {
    Ok(u16::from_be_bytes(take(input, 2)?.try_into().unwrap()))
}

fn dword(input: &mut &[u8]) -> io::Result<u32> {
    Ok(u32::from_be_bytes(take(input, 4)?.try_into().unwrap()))
}

fn element<'a>(input: &mut &'a [u8]) -> io::Result<(u8, &'a [u8])> {
    let tag = take(input, 1)?[0];
    let kind = tag >> 3;
    let size = tag & 7;
    let len = match (kind, size) {
        (0, 0) => 0,
        (0, _) => return Err(invalid()),
        (_, 0..=4) => 1 << size,
        (_, 5) => take(input, 1)?[0] as usize,
        (_, 6) => word(input)? as usize,
        (_, 7) => dword(input)? as usize,
        _ => unreachable!(),
    };
    Ok((tag, take(input, len)?))
}

fn sequence<'a>(input: &mut &'a [u8]) -> io::Result<&'a [u8]> {
    let (tag, data) = element(input)?;
    if !(0x35..=0x37).contains(&tag) {
        return Err(invalid());
    }
    Ok(data)
}

fn uuid128(value: &str) -> [u8; 16] {
    let mut data = crate::uuid_string_to_mgmt_le_bytes(value).expect("fixed Bluetooth UUID");
    data.reverse();
    data
}

fn short_uuid(value: u16) -> [u8; 16] {
    let mut data = BASE_UUID;
    data[2..4].copy_from_slice(&value.to_be_bytes());
    data
}

fn read_uuid(input: &mut &[u8]) -> io::Result<[u8; 16]> {
    let (tag, bytes) = element(input)?;
    match tag {
        0x19 => Ok(short_uuid(u16::from_be_bytes(bytes.try_into().unwrap()))),
        0x1a => {
            let mut data = BASE_UUID;
            data[..4].copy_from_slice(bytes);
            Ok(data)
        }
        0x1c => Ok(bytes.try_into().unwrap()),
        _ => Err(invalid()),
    }
}

fn search_pattern(input: &mut &[u8]) -> io::Result<Vec<[u8; 16]>> {
    let mut data = sequence(input)?;
    let mut uuids = Vec::new();
    while !data.is_empty() && uuids.len() < 12 {
        uuids.push(read_uuid(&mut data)?);
    }
    if uuids.is_empty() || !data.is_empty() {
        return Err(invalid());
    }
    Ok(uuids)
}

fn attribute_ranges(input: &mut &[u8]) -> io::Result<Vec<(u16, u16)>> {
    let mut attrs = sequence(input)?;
    let mut ranges = Vec::new();
    while !attrs.is_empty() && ranges.len() < 64 {
        let (tag, data) = element(&mut attrs)?;
        let mut data = data;
        let first = word(&mut data)?;
        let last = match tag {
            0x09 => first,
            0x0a => word(&mut data)?,
            _ => return Err(invalid()),
        };
        if last < first {
            return Err(invalid());
        }
        ranges.push((first, last));
    }
    if ranges.is_empty() || !attrs.is_empty() {
        return Err(invalid());
    }
    Ok(ranges)
}

fn wrap_seq(data: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(data.len() + 3);
    if data.len() <= u8::MAX as usize {
        output.extend_from_slice(&[0x35, data.len() as u8]);
    } else {
        output.push(0x36);
        output.extend_from_slice(&(data.len() as u16).to_be_bytes());
    }
    output.extend_from_slice(data);
    output
}

struct Record {
    handle: u32,
    class: [u8; 16],
    attributes: Vec<(u16, Vec<u8>)>,
}

impl Record {
    fn iap(handle: u32, uuid: &str, name: &str) -> Self {
        let class = uuid128(uuid);
        let mut handle_data = vec![0x0a];
        handle_data.extend_from_slice(&handle.to_be_bytes());
        let mut service_uuid = vec![0x1c];
        service_uuid.extend_from_slice(&class);
        let mut service_name = vec![0x25, name.len() as u8];
        service_name.extend_from_slice(name.as_bytes());
        Self {
            handle,
            class,
            attributes: vec![
                (0, handle_data),
                (1, wrap_seq(&service_uuid)),
                (4, vec![0x35, 12, 0x35, 3, 0x19, 1, 0, 0x35, 5, 0x19, 0, 3, 8, IAP_CHANNEL as u8]),
                (5, vec![0x35, 3, 0x19, 0x10, 2]),
                (8, vec![8, 255]),
                (9, vec![0x35, 8, 0x35, 6, 0x19, 0x11, 1, 9, 1, 2]),
                (0x0100, service_name),
            ],
        }
    }

    fn matches(&self, uuids: &[[u8; 16]]) -> bool {
        uuids.iter().all(|uuid| {
            *uuid == self.class
                || [0x0100, 0x0003, 0x1002, 0x1101]
                    .into_iter()
                    .any(|n| short_uuid(n) == *uuid)
        })
    }

    fn select(&self, ranges: &[(u16, u16)]) -> Vec<u8> {
        let mut data = Vec::new();
        for (id, value) in &self.attributes {
            if ranges.iter().any(|(start, end)| start <= id && id <= end) {
                data.push(0x09);
                data.extend_from_slice(&id.to_be_bytes());
                data.extend_from_slice(value);
            }
        }
        wrap_seq(&data)
    }
}

fn pdu(op: u8, tx: u16, payload: &[u8]) -> Vec<u8> {
    let mut packet = vec![op];
    packet.extend_from_slice(&tx.to_be_bytes());
    packet.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    packet.extend_from_slice(payload);
    packet
}

fn decode(packet: &[u8]) -> io::Result<(u8, u16, &[u8])> {
    let mut rest = packet;
    let op = take(&mut rest, 1)?[0];
    let tx = word(&mut rest)?;
    let len = word(&mut rest)? as usize;
    if len != rest.len() || packet.len() > MTU {
        return Err(invalid());
    }
    Ok((op, tx, rest))
}

fn continuation<'a>(input: &mut &'a [u8]) -> io::Result<&'a [u8]> {
    let count = take(input, 1)?[0] as usize;
    if count > 16 || count != input.len() {
        return Err(invalid());
    }
    take(input, count)
}

struct Cursor {
    op: u8,
    query: Vec<u8>,
    offset: usize,
}

pub struct Server {
    records: Vec<Record>,
    cursor: Option<Cursor>,
}

impl Server {
    pub fn new(phone: Option<bool>) -> Self {
        let mut records = Vec::new();
        if let Some(phone) = phone {
            records.push(Record::iap(0x10000, IAP_SERVER_UUID, "Wireless iAP"));
            if phone {
                records.push(Record::iap(0x10001, IAP_V2_UUID, "Wireless iAP v2"));
            }
        }
        Self { records, cursor: None }
    }

    pub fn reply(&mut self, packet: &[u8]) -> Vec<u8> {
        let result = decode(packet)
            .map_err(|_| 0x0004u16)
            .and_then(|(op, tx, payload)| self.handle(op, payload).map(|body| pdu(op + 1, tx, &body)));
        result.unwrap_or_else(|code| {
            self.cursor = None;
            let tx = packet
                .get(1..3)
                .map_or(0, |b| u16::from_be_bytes(b.try_into().unwrap()));
            pdu(1, tx, &code.to_be_bytes())
        })
    }

    fn handle(&mut self, op: u8, payload: &[u8]) -> Result<Vec<u8>, u16> {
        let syntax = |_| 0x0003u16;
        let mut rest = payload;
        let handles = op == 2;
        let (max, data) = match op {
            2 => {
                let uuids = search_pattern(&mut rest).map_err(syntax)?;
                let max = word(&mut rest).map_err(syntax)? as usize;
                let data = self
                    .records
                    .iter()
                    .filter(|r| r.matches(&uuids))
                    .take(max)
                    .flat_map(|r| r.handle.to_be_bytes())
                    .collect::<Vec<_>>();
                (max, data)
            }
            4 => {
                let handle = dword(&mut rest).map_err(syntax)?;
                let max = word(&mut rest).map_err(syntax)? as usize;
                let ranges = attribute_ranges(&mut rest).map_err(syntax)?;
                let record = self
                    .records
                    .iter()
                    .find(|r| r.handle == handle)
                    .ok_or(0x0002u16)?;
                (max, record.select(&ranges))
            }
            6 => {
                let uuids = search_pattern(&mut rest).map_err(syntax)?;
                let max = word(&mut rest).map_err(syntax)? as usize;
                let ranges = attribute_ranges(&mut rest).map_err(syntax)?;
                let body = self
                    .records
                    .iter()
                    .filter(|r| r.matches(&uuids))
                    .flat_map(|r| r.select(&ranges))
                    .collect::<Vec<_>>();
                (max, wrap_seq(&body))
            }
            _ => return Err(0x0003),
        };
        if max < if handles { 1 } else { 7 } {
            return Err(0x0003);
        }
        let query = &payload[..payload.len() - rest.len()];
        let token = continuation(&mut rest).map_err(|_| 0x0005u16)?;
        let offset = if token.is_empty() {
            0
        } else {
            self.cursor
                .take()
                .filter(|c| c.op == op && c.query == query && c.offset.to_be_bytes() == token)
                .ok_or(0x0005u16)?
                .offset
        };
        let end = (offset + if handles { PAGE } else { PAGE.min(max) }).min(data.len());
        let mut response = Vec::new();
        if handles {
            response.extend_from_slice(&((data.len() / 4) as u16).to_be_bytes());
            response.extend_from_slice(&(((end - offset) / 4) as u16).to_be_bytes());
        } else {
            response.extend_from_slice(&((end - offset) as u16).to_be_bytes());
        }
        response.extend_from_slice(&data[offset..end]);
        self.cursor = None;
        if end == data.len() {
            response.push(0);
        } else {
            let token = end.to_be_bytes();
            response.push(token.len() as u8);
            response.extend_from_slice(&token);
            self.cursor = Some(Cursor {
                op,
                query: query.to_vec(),
                offset: end,
            });
        }
        Ok(response)
    }
}

pub struct Discovery {
    uuid: [u8; 16],
    tx: u16,
    token: Vec<u8>,
    result: Vec<u8>,
}

impl Discovery {
    pub fn new(uuid: &str) -> Self {
        Self {
            uuid: uuid128(uuid),
            tx: 0,
            token: Vec::new(),
            result: Vec::new(),
        }
    }

    pub fn request(&mut self) -> io::Result<Vec<u8>> {
        if self.tx as usize >= MAX_PAGES {
            return Err(invalid());
        }
        self.tx += 1;
        let mut body = vec![0x35, 17, 0x1c];
        body.extend_from_slice(&self.uuid);
        body.extend_from_slice(&(PAGE as u16).to_be_bytes());
        // Request the service-class list and protocol descriptor list only.
        body.extend_from_slice(&[0x35, 6, 9, 0, 1, 9, 0, 4, self.token.len() as u8]);
        body.extend_from_slice(&self.token);
        Ok(pdu(6, self.tx, &body))
    }

    pub fn receive(&mut self, packet: &[u8]) -> io::Result<Option<u8>> {
        let (op, tx, mut body) = decode(packet)?;
        if op != 7 || tx != self.tx {
            return Err(invalid());
        }
        let count = word(&mut body)? as usize;
        if count > PAGE || self.result.len() + count > MAX_RESULT {
            return Err(invalid());
        }
        self.result.extend_from_slice(take(&mut body, count)?);
        let token = continuation(&mut body)?;
        if token.is_empty() {
            return find_channel(&self.result, self.uuid).map(Some);
        }
        if count == 0 || self.token == token {
            return Err(invalid());
        }
        self.token = token.to_vec();
        Ok(None)
    }
}

fn find_channel(mut packet: &[u8], expected: [u8; 16]) -> io::Result<u8> {
    let mut records = sequence(&mut packet)?;
    if !packet.is_empty() {
        return Err(invalid());
    }
    let mut channel = None;
    while !records.is_empty() {
        let mut attrs = sequence(&mut records)?;
        let mut class = false;
        let mut protocols = None;
        let mut previous = None;
        while !attrs.is_empty() {
            if take(&mut attrs, 1)?[0] != 9 {
                return Err(invalid());
            }
            let id = word(&mut attrs)?;
            if previous.is_some_and(|p| id <= p) {
                return Err(invalid());
            }
            previous = Some(id);
            match id {
                1 => {
                    let mut classes = sequence(&mut attrs)?;
                    while !classes.is_empty() {
                        class |= read_uuid(&mut classes)? == expected;
                    }
                }
                4 => protocols = Some(sequence(&mut attrs)?),
                _ => {
                    element(&mut attrs)?;
                }
            }
        }
        if !class {
            continue;
        }
        if let Some(mut protocols) = protocols {
            let mut l2cap = false;
            while !protocols.is_empty() {
                let mut descriptor = sequence(&mut protocols)?;
                let kind = read_uuid(&mut descriptor)?;
                if kind == short_uuid(0x0100) {
                    l2cap = true;
                } else if l2cap && kind == short_uuid(3) {
                    let (tag, number) = element(&mut descriptor)?;
                    if tag != 8 || !(1..=30).contains(&number[0]) || !descriptor.is_empty() {
                        return Err(invalid());
                    }
                    if channel.replace(number[0]).is_some() {
                        return Err(invalid());
                    }
                }
            }
        }
    }
    channel.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "peer does not advertise the iAP2 RFCOMM service"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_round_trip_and_missing_service() {
        let mut server = Server::new(Some(true));
        for uuid in [IAP_SERVER_UUID, IAP_V2_UUID] {
            let mut discovery = Discovery::new(uuid);
            let request = discovery.request().unwrap();
            assert_eq!(discovery.receive(&server.reply(&request)).unwrap(), Some(19));
        }
        let mut discovery = Discovery::new(crate::IAP_CLIENT_UUID);
        let request = discovery.request().unwrap();
        assert_eq!(
            discovery
                .receive(&server.reply(&request))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn continuation_is_bound_to_request_and_consumed() {
        let mut server = Server::new(Some(false));
        let mut query = vec![0x35, 17, 0x1c];
        query.extend_from_slice(&uuid128(IAP_SERVER_UUID));
        query.extend_from_slice(&[0, 7, 0x35, 5, 0x0a, 0, 0, 0xff, 0xff]);
        let mut first = query.clone();
        first.push(0);
        let response = server.reply(&pdu(6, 1, &first));
        assert_eq!(&response[..7], &[7, 0, 1, 0, (response.len() - 5) as u8, 0, 7]);
        query.extend_from_slice(&response[14..]);
        assert_eq!(server.reply(&pdu(6, 2, &query))[0], 7);
        assert_eq!(server.reply(&pdu(6, 3, &query))[5..], [0, 5]);
        server.reply(&pdu(6, 4, &first));
        query[20] = 8;
        assert_eq!(server.reply(&pdu(6, 5, &query))[5..], [0, 5]);
    }

    #[test]
    fn short_packets_and_untrusted_lengths_are_rejected() {
        let mut server = Server::new(Some(false));
        for packet in [vec![], vec![6, 0, 1, 0, 1], pdu(6, 2, &[0x37, 255, 255, 255, 255])] {
            assert_eq!(server.reply(&packet)[0], 1);
        }
        let mut discovery = Discovery::new(IAP_SERVER_UUID);
        discovery.request().unwrap();
        assert!(discovery.receive(&pdu(7, 2, &[0, 0, 0])).is_err());
        assert!(discovery.receive(&pdu(7, 1, &[0, 0, 1, 42])).is_err());
    }
}
