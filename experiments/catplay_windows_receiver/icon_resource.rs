//! Dependency-free MSVC .res writer for the approved multi-size ICO.
//! The .res format uses ordinal type/name pairs and DWORD-aligned records.
//! Keep the group ID in sync with desktop and setup icon loading.
use std::io::{self, ErrorKind};

const GROUP_ID: u16 = 101;

fn word(out: &mut Vec<u8>, n: u16) { out.extend(n.to_le_bytes()); }
fn dword(out: &mut Vec<u8>, n: u32) { out.extend(n.to_le_bytes()); }

fn record(out: &mut Vec<u8>, kind: u16, id: u16, data: &[u8]) {
    dword(out, data.len() as u32);
    dword(out, 32);
    word(out, 0xffff);
    word(out, kind);
    word(out, 0xffff);
    word(out, id);
    dword(out, 0);
    word(out, if kind == 0 { 0 } else { 0x1030 });
    word(out, if kind == 0 { 0 } else { 0x0409 });
    dword(out, 0);
    dword(out, 0);
    out.extend(data);
    while out.len() % 4 != 0 { out.push(0); }
}

pub fn compile_icon(ico: &[u8]) -> io::Result<Vec<u8>> {
    let invalid = || io::Error::new(ErrorKind::InvalidData, "invalid CatPlay ICO");
    if ico.len() < 6 || ico[..4] != [0, 0, 1, 0] { return Err(invalid()); }
    let count = u16::from_le_bytes([ico[4], ico[5]]);
    let table_end = 6 + usize::from(count) * 16;
    if count == 0 || ico.len() < table_end { return Err(invalid()); }
    let mut out = Vec::new();
    record(&mut out, 0, 0, &[]);
    let mut group = ico[..6].to_vec();
    for (index, entry) in ico[6..table_end].chunks_exact(16).enumerate() {
        let size = u32::from_le_bytes(entry[8..12].try_into().unwrap()) as usize;
        let start = u32::from_le_bytes(entry[12..16].try_into().unwrap()) as usize;
        let end = start.checked_add(size).ok_or_else(invalid)?;
        if size == 0 || start < table_end || end > ico.len() { return Err(invalid()); }
        let id = (index + 1) as u16;
        record(&mut out, 3, id, &ico[start..end]); // RT_ICON
        group.extend(&entry[..12]);
        word(&mut group, id);
    }
    record(&mut out, 14, GROUP_ID, &group); // RT_GROUP_ICON
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resource_has_all_nine_frames_and_group_references() {
        let ico = include_bytes!("assets/catplay.ico");
        let res = compile_icon(ico).unwrap();
        let mut pos = 0;
        let mut records = Vec::new();
        while pos < res.len() {
            let size = u32::from_le_bytes(res[pos..pos+4].try_into().unwrap()) as usize;
            assert_eq!(&res[pos+4..pos+8], &32u32.to_le_bytes());
            let kind = u16::from_le_bytes(res[pos+10..pos+12].try_into().unwrap());
            let id = u16::from_le_bytes(res[pos+14..pos+16].try_into().unwrap());
            records.push((kind, id, &res[pos+32..pos+32+size]));
            pos = (pos+32+size+3) & !3;
        }
        assert_eq!(records.len(), 11);
        assert_eq!(records[0], (0, 0, &[][..]));
        let (kind, id, group) = records[10];
        assert_eq!((kind, id), (14, 101));
        assert_eq!(&group[..6], &ico[..6]);
        for (index, entry) in group[6..].chunks_exact(14).enumerate() {
            let src = &ico[6+index*16..22+index*16];
            assert_eq!(&entry[..12], &src[..12]);
            assert_eq!(u16::from_le_bytes(entry[12..14].try_into().unwrap()), (index+1) as u16);
            let n = u32::from_le_bytes(src[8..12].try_into().unwrap()) as usize;
            let off = u32::from_le_bytes(src[12..16].try_into().unwrap()) as usize;
            assert_eq!(records[index+1], (3, (index+1) as u16, &ico[off..off+n]));
        }
        assert!(compile_icon(&ico[..ico.len()-1]).is_err());
    }
}
