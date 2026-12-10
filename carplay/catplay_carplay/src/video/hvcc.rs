use log::debug;

use crate::video::{topology::{hevc_pps, hevc_sps, hevc_vps_id}, AvccConfig, HevcNalType};

const START_CODE: [u8; 4] = [0, 0, 0, 1];

#[derive(Debug, PartialEq, Clone)]
pub struct HvccConfig {
    pub nal_size_len: usize,
    pub vps_sps_pps: Vec<u8>,
}

/// Serialize AnnexB VPS/SPS/PPS (stored in [`AvccConfig::sps_pps`]) to HEVCDecoderConfigurationRecord (`hvcC`).
pub fn hvcc_config_serialize(avcc: &AvccConfig) -> Option<Vec<u8>> {
    if !(avcc.nal_size_len == 1 || avcc.nal_size_len == 2 || avcc.nal_size_len == 4) {
        return None;
    }

    let mut vps_list = Vec::new();
    let mut sps_list = Vec::new();
    let mut pps_list = Vec::new();

    if avcc.sps_pps.len() > 1_048_576 { return None; }

    let mut pos = 0;
    let mut nal_start = None;
    while pos + 3 < avcc.sps_pps.len() {
        if avcc.sps_pps[pos..].starts_with(&START_CODE) {
            if let Some(start) = nal_start {
                let nal = &avcc.sps_pps[start..pos];
                if !nal.is_empty() {
                    match HevcNalType::from_byte(nal[0]) {
                        HevcNalType::VpsNut => vps_list.push(nal.to_vec()),
                        HevcNalType::SpsNut => sps_list.push(nal.to_vec()),
                        HevcNalType::PpsNut => pps_list.push(nal.to_vec()),
                        _ => {}
                    }
                }
            }
            nal_start = Some(pos + 4);
            pos += 4;
        } else {
            pos += 1;
        }
    }
    if let Some(start) = nal_start {
        let nal = &avcc.sps_pps[start..];
        if !nal.is_empty() {
            match HevcNalType::from_byte(nal[0]) {
                HevcNalType::VpsNut => vps_list.push(nal.to_vec()),
                HevcNalType::SpsNut => sps_list.push(nal.to_vec()),
                HevcNalType::PpsNut => pps_list.push(nal.to_vec()),
                _ => {}
            }
        }
    }

    if vps_list.is_empty() || sps_list.is_empty() || pps_list.is_empty() {
        return None;
    }

    let vps_ids: Vec<_> = vps_list.iter().filter_map(|n| hevc_vps_id(n)).collect();
    let sps_parsed: Vec<_> = sps_list.iter().filter_map(|n| hevc_sps(n)).collect();
    let pps_parsed: Vec<_> = pps_list.iter().filter_map(|n| hevc_pps(n)).collect();
    let sps = sps_parsed.iter().find(|s| vps_ids.contains(&s.vps) && pps_parsed.iter().any(|p| p.sps == s.sps))?;
    if vps_ids.len() != vps_list.len() || sps_parsed.len() != sps_list.len() || pps_parsed.len() != pps_list.len() { return None; }
    if vps_list.iter().chain(&sps_list).chain(&pps_list).any(|n| n.len() > u16::MAX as usize) { return None; }
    if [vps_list.len(), sps_list.len(), pps_list.len()].iter().any(|&n| n > u16::MAX as usize) { return None; }
    // hvcC bit_depth_{luma,chroma}_minus8 are 3-bit fields: only depths 8..=15 are representable.
    if !(8..=15).contains(&sps.luma_bits) || !(8..=15).contains(&sps.chroma_bits) { return None; }
    let profile = ((sps.profile_space << 6) | (u32::from(sps.tier) << 5) | sps.profile) as u8;
    let compatibility = sps.compatibility.to_be_bytes();
    let constraints = sps.constraints.to_be_bytes();

    let mut out = vec![
        0x01, // configurationVersion
        profile,
        compatibility[0], compatibility[1], compatibility[2], compatibility[3],
        constraints[2], constraints[3], constraints[4], constraints[5], constraints[6], constraints[7],
        sps.level as u8,
        0xF0,
        0x00, // reserved + min_spatial_segmentation_idc
        0xFC, // reserved + parallelismType
        0xFC | (sps.chroma as u8), // reserved + chromaFormat
        0xF8 | ((sps.luma_bits - 8) as u8),
        0xF8 | ((sps.chroma_bits - 8) as u8),
        0x00,
        0x00,                                   // avgFrameRate
        ((sps.temporal_layers.min(7) as u8) << 3) | (u8::from(sps.temporal_id_nested) << 2) | ((avcc.nal_size_len - 1) as u8),
        0x00,                                   // numOfArrays (filled below)
    ];

    let mut num_arrays = 0u8;
    let mut append_array = |nal_type: u8, nals: &[Vec<u8>]| {
        if nals.is_empty() {
            return;
        }
        num_arrays = num_arrays.saturating_add(1);
        out.push(0x80 | nal_type); // array_completeness=1 + nal_unit_type
        out.extend_from_slice(&(nals.len() as u16).to_be_bytes());
        for nal in nals {
            out.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            out.extend_from_slice(nal);
        }
    };

    append_array(32, &vps_list);
    append_array(33, &sps_list);
    append_array(34, &pps_list);
    out[22] = num_arrays;

    Some(out)
}

/// Extract codec configuration payload from a Visual Sample Entry (`avc1`/`hvc1`) blob.
///
/// Returns tuple `(atom_tag, atom_payload)` where tag is typically `avcC` or `hvcC`.
pub fn hvcc_sample_entry_extract_codec_config(data: &[u8]) -> Option<([u8; 4], Vec<u8>)> {
    const IMAGE_DESCRIPTION_BASE_LEN: usize = 86;
    if data.len() < IMAGE_DESCRIPTION_BASE_LEN + 8 {
        return None;
    }

    let id_size = u32::from_be_bytes(data[0..4].try_into().ok()?) as usize;
    let limit = id_size.min(data.len());
    if limit < IMAGE_DESCRIPTION_BASE_LEN + 8 {
        return None;
    }

    let mut pos = IMAGE_DESCRIPTION_BASE_LEN;
    while pos + 8 <= limit {
        let atom_size = u32::from_be_bytes(data[pos..pos + 4].try_into().ok()?) as usize;
        if atom_size < 8 || pos + atom_size > limit {
            return None;
        }
        let atom_tag: [u8; 4] = data[pos + 4..pos + 8].try_into().ok()?;
        if &atom_tag == b"avcC" || &atom_tag == b"hvcC" {
            return Some((atom_tag, data[pos + 8..pos + atom_size].to_vec()));
        }
        pos += atom_size;
    }

    None
}

/// Deserialize HEVCDecoderConfigurationRecord (`hvcC`) into AnnexB parameter sets.
///
/// This is HEVC equivalent of `avcc_config_deserialize`.
pub fn hvcc_config_deserialize(data: &[u8]) -> Option<HvccConfig> {
    // Full fixed header up to and including numOfArrays.
    if data.len() < 23 || data.len() > 1_048_576 || data[0] != 1 {
        return None;
    }

    // Byte 21: constantFrameRate(2) + numTemporalLayers(3) + temporalIdNested(1) + lengthSizeMinusOne(2)
    let nal_size_len = ((data[21] & 0x03) + 1) as usize;
    if !(nal_size_len == 1 || nal_size_len == 2 || nal_size_len == 4) {
        return None;
    }

    let num_of_arrays = data[22] as usize;
    let mut pos = 23;
    let mut header = Vec::new();

    for _ in 0..num_of_arrays {
        if pos + 3 > data.len() {
            return None;
        }
        // array header:
        // byte 0: array_completeness(1) + reserved(1) + nal_unit_type(6)
        let _nal_unit_type = data[pos] & 0x3f;
        pos += 1;
        let num_nalus = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2;

        for _ in 0..num_nalus {
            if pos + 2 > data.len() {
                return None;
            }
            let len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
            pos += 2;
            if pos + len > data.len() {
                return None;
            }
            header.extend_from_slice(&START_CODE);
            header.extend_from_slice(&data[pos..pos + len]);
            pos += len;
        }
    }
    if pos != data.len() { return None; }

    debug!(
        "Parsed HVCC header: {:?}",
        HvccConfig {
            nal_size_len,
            vps_sps_pps: header.clone(),
        }
    );

    Some(HvccConfig {
        nal_size_len,
        vps_sps_pps: header,
    })
}

/// Builds a Visual Sample Entry atom (`stsd` payload item) from legacy codec config bytes
/// (`avcC`/`hvcC` body).
///
/// Output layout:
/// `[ImageDescriptionBase][child_atom_size:u32][child_atom_fourcc:u32][child_atom_payload...]`
pub fn hvcc_write_stsd_atom_from_old_format(width: u32, height: u32, config_payload: &[u8]) -> Vec<u8> {
    hvcc_write_stsd_atom_from_old_format_with_tags(width, height, config_payload, *b"avc1", *b"avcC")
}

/// Same as [`write_stsd_atom_from_old_format`] but allows choosing sample-entry/child atom tags,
/// e.g. (`hvc1`, `hvcC`) for HEVC.
pub fn hvcc_write_stsd_atom_from_old_format_with_tags(
    width: u32,
    height: u32,
    config_payload: &[u8],
    sample_entry_tag: [u8; 4],
    config_atom_tag: [u8; 4],
) -> Vec<u8> {
    const IMAGE_DESCRIPTION_BASE_LEN: usize = 86;
    let child_atom_size = (config_payload.len() + 8) as u32;
    let id_size = (IMAGE_DESCRIPTION_BASE_LEN + config_payload.len() + 8) as u32;

    let mut out = Vec::with_capacity(id_size as usize);

    // ImageDescriptionBase
    out.extend_from_slice(&id_size.to_be_bytes()); // idSize
    out.extend_from_slice(&sample_entry_tag); // cType ('avc1'/'hvc1')
    out.extend_from_slice(&0u32.to_be_bytes()); // resvd1
    out.extend_from_slice(&0u16.to_be_bytes()); // resvd2
    out.extend_from_slice(&0x00FFu16.to_be_bytes()); // dataRefIndex
    out.extend_from_slice(&0u16.to_be_bytes()); // version
    out.extend_from_slice(&0u16.to_be_bytes()); // revisionLevel
    out.extend_from_slice(&0u32.to_be_bytes()); // vendor
    out.extend_from_slice(&0u32.to_be_bytes()); // temporalQuality
    out.extend_from_slice(&0u32.to_be_bytes()); // spatialQuality
    out.extend_from_slice(&(width as u16).to_be_bytes()); // width
    out.extend_from_slice(&(height as u16).to_be_bytes()); // height
    out.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // hRes (72 dpi)
    out.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // vRes (72 dpi)
    out.extend_from_slice(&0u32.to_be_bytes()); // dataSize
    out.extend_from_slice(&1u16.to_be_bytes()); // frameCount

    let mut name = [0u8; 32];
    name[0] = 6;
    name[1..7].copy_from_slice(b"'1cva'");
    out.extend_from_slice(&name);

    out.extend_from_slice(&24u16.to_be_bytes()); // depth
    out.extend_from_slice(&0xFFFFu16.to_be_bytes()); // clutID (-1)

    // child atom: [size][fourcc][payload]
    out.extend_from_slice(&child_atom_size.to_be_bytes());
    out.extend_from_slice(&config_atom_tag);
    out.extend_from_slice(config_payload);

    debug_assert_eq!(out.len(), id_size as usize);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::AvccConfig;

    struct Bits(Vec<bool>);
    impl Bits {
        fn put(&mut self, value:u64, count:usize) { for bit in (0..count).rev() { self.0.push((value>>bit)&1 != 0); } }
        fn ue(&mut self, value:u32) { let code=value+1; let width=(u32::BITS-code.leading_zeros()) as usize; self.put(0,width-1); self.put(code as u64,width); }
        fn nal(self, header:[u8;2])->Vec<u8> {
            let mut bits=self.0; bits.push(true); while bits.len()%8!=0 { bits.push(false); }
            let mut nal=header.to_vec(); nal.extend(bits.chunks(8).map(|c| c.iter().fold(0,|v,b|(v<<1)|u8::from(*b)))); nal
        }
    }
    fn realistic_parameter_sets()->Vec<u8> {
        realistic_parameter_sets_with_bit_depth(0, 0)
    }
    fn realistic_parameter_sets_with_bit_depth(luma_minus8:u32, chroma_minus8:u32)->Vec<u8> {
        let mut vps=Bits(Vec::new()); vps.put(0,4);
        let mut sps=Bits(Vec::new());
        sps.put(0,4); sps.put(0,3); sps.put(1,1); sps.put(0,2); sps.put(0,1); sps.put(1,5);
        sps.put(0x6000_0000,32); sps.put(0x9000_0000_0000,48); sps.put(120,8);
        sps.ue(0); sps.ue(1); sps.ue(64); sps.ue(64); sps.put(0,1);
        sps.ue(luma_minus8); sps.ue(chroma_minus8); sps.ue(0); sps.put(1,1); sps.ue(3); sps.ue(0); sps.ue(0); sps.ue(0); sps.ue(3);
        let mut pps=Bits(Vec::new());
        pps.ue(0); pps.ue(0); pps.put(0,7); pps.ue(0); pps.ue(0); pps.ue(0); pps.put(0,2); pps.put(0,1);
        pps.ue(0); pps.ue(0); pps.put(0,4); pps.put(0,2);
        [vps.nal([0x40,1]),sps.nal([0x42,1]),pps.nal([0x44,1])].iter().flat_map(|n| [START_CODE.as_slice(),n].concat()).collect()
    }

    #[test]
    fn test_write_stsd_atom_from_old_format_avcc() {
        let avcc = [1u8, 2, 3, 4, 5];
        let out = hvcc_write_stsd_atom_from_old_format(1920, 1080, &avcc);

        // idSize
        assert_eq!(u32::from_be_bytes(out[0..4].try_into().unwrap()) as usize, 86 + 8 + avcc.len());
        // cType
        assert_eq!(&out[4..8], b"avc1");
        // width/height offsets in ImageDescriptionBase
        assert_eq!(u16::from_be_bytes(out[32..34].try_into().unwrap()), 1920);
        assert_eq!(u16::from_be_bytes(out[34..36].try_into().unwrap()), 1080);
        // trailing atom
        assert_eq!(&out[86 + 4..86 + 8], b"avcC");
        assert_eq!(&out[86 + 8..], &avcc);
    }

    #[test]
    fn test_hvcc_config_deserialize() {
        // minimal-ish hvcC with 3 arrays: VPS, SPS, PPS
        let hvcc: Vec<u8> = vec![
            0x01, // configurationVersion
            0x01, // profile/tier/idc
            0, 0, 0, 0, // profile_compatibility_flags
            0, 0, 0, 0, 0, 0,    // constraint flags
            0x78, // level
            0xF0, 0x00, // min_spatial_segmentation_idc
            0xFC, // parallelismType
            0xFD, // chromaFormat
            0xF8, // bitDepthLumaMinus8
            0xF8, // bitDepthChromaMinus8
            0x00, 0x00, // avgFrameRate
            0xFF, // constantFrameRate/temporalIdNested/lengthSizeMinusOne => 4-byte NAL size
            0x03, // numOfArrays
            0x20, // VPS type(32)
            0x00, 0x01, // numNalus
            0x00, 0x02, 0x40, 0x01, // nal length + nal
            0x21, // SPS type(33)
            0x00, 0x01, // numNalus
            0x00, 0x03, 0x42, 0x01, 0x01, // nal length + nal
            0x22, // PPS type(34)
            0x00, 0x01, // numNalus
            0x00, 0x02, 0x44, 0x01, // nal length + nal
        ];

        let parsed = hvcc_config_deserialize(&hvcc).expect("hvcc should parse");
        assert_eq!(parsed.nal_size_len, 4);
        assert_eq!(
            parsed.vps_sps_pps,
            vec![
                0, 0, 0, 1, 0x40, 0x01, //
                0, 0, 0, 1, 0x42, 0x01, 0x01, //
                0, 0, 0, 1, 0x44, 0x01
            ]
        );
    }

    #[test]
    fn test_sample_entry_extract_codec_config_hvcc() {
        let hvcc = vec![1u8, 2, 3, 4];
        let atom = hvcc_write_stsd_atom_from_old_format_with_tags(1280, 720, &hvcc, *b"hvc1", *b"hvcC");
        let (tag, payload) = hvcc_sample_entry_extract_codec_config(&atom).expect("should extract");
        assert_eq!(&tag, b"hvcC");
        assert_eq!(payload, hvcc);
    }

    #[test]
    fn test_hvcc_config_serialize_roundtrip() {
        let cfg = AvccConfig { nal_size_len:4, sps_pps:realistic_parameter_sets() };

        let hvcc = hvcc_config_serialize(&cfg).expect("hvcc should serialize");
        let parsed = hvcc_config_deserialize(&hvcc).expect("hvcc should parse");
        assert_eq!(parsed.nal_size_len, 4);
        assert_eq!(parsed.vps_sps_pps, cfg.sps_pps);
    }

    #[test]
    fn hvcc_uses_sps_metadata_and_rejects_incoherent_sets() {
        let cfg=AvccConfig { nal_size_len:4, sps_pps:realistic_parameter_sets() };
        let hvcc=hvcc_config_serialize(&cfg).unwrap();
        assert_eq!(hvcc[1],1);
        assert_eq!(&hvcc[2..6],&[0x60,0,0,0]);
        assert_eq!(&hvcc[6..12],&[0x90,0,0,0,0,0]);
        assert_eq!(hvcc[12],120);
        assert_eq!(hvcc[16],0xfd);
        assert_eq!((hvcc[17],hvcc[18]),(0xf8,0xf8));
        assert_eq!(hvcc[21],0x0f);
        assert_eq!(hvcc_config_deserialize(&hvcc).unwrap().vps_sps_pps,cfg.sps_pps);
        let no_vps=cfg.sps_pps[4..].to_vec();
        assert!(hvcc_config_serialize(&AvccConfig { sps_pps:no_vps, ..cfg.clone() }).is_none());
        let mut malformed=cfg.clone(); malformed.sps_pps[11] |= 0x80;
        assert!(hvcc_config_serialize(&malformed).is_none());
        let mut unlinked=cfg; unlinked.sps_pps[6]|=0x80;
        assert!(hvcc_config_serialize(&unlinked).is_none());
    }

    #[test]
    fn hvcc_bit_depth_is_range_checked_at_serialization() {
        let cfg_with = |luma_minus8, chroma_minus8| AvccConfig { nal_size_len: 4, sps_pps: realistic_parameter_sets_with_bit_depth(luma_minus8, chroma_minus8) };

        // Upper representable bound: 15-bit luma/chroma encodes bit_depth_minus8 = 7 (0xF8 | 7).
        let hvcc = hvcc_config_serialize(&cfg_with(7, 7)).expect("15-bit SPS should serialize");
        assert_eq!((hvcc[17], hvcc[18]), (0xFF, 0xFF));

        // 16-bit luma or chroma is not representable in the 3-bit field and must fail closed
        // instead of wrapping into the reserved bits (0xF8 | 8 would encode 8-bit).
        assert!(hvcc_config_serialize(&cfg_with(8, 0)).is_none());
        assert!(hvcc_config_serialize(&cfg_with(0, 8)).is_none());
        assert!(hvcc_config_serialize(&cfg_with(8, 8)).is_none());

        // Default 8-bit parity is unchanged.
        let hvcc = hvcc_config_serialize(&cfg_with(0, 0)).expect("8-bit SPS should serialize");
        assert_eq!((hvcc[17], hvcc[18]), (0xF8, 0xF8));
    }
}
