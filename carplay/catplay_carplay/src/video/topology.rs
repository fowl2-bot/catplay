//! Bounded prefix-only structural diagnostics. Not a complete bitstream validator.
//! Matching topology does not imply independent prediction or stitchability.
struct Bits {
    data: [u8; 128],
    len: usize,
    pos: usize,
}
impl Bits {
    fn from_ebsp(src: &[u8]) -> Option<Self> {
        let mut b = Self { data: [0;128], len:0, pos:0 };
        let mut zeros = 0;
        for (i, &v) in src.iter().take(192).enumerate() {
            if b.len == b.data.len() { break; }
            if zeros == 2 && v == 3 {
                if *src.get(i+1)? > 3 { return None; }
                zeros = 0;
                continue;
            }
            b.data[b.len] = v;
            b.len += 1;
            zeros = if v == 0 { (zeros+1).min(2) } else { 0 };
        }
        Some(b)
    }
    fn read(&mut self, n: usize) -> Option<u32> {
        if n > 32 || self.pos.checked_add(n)? > self.len*8 { return None; }
        let mut v = 0;
        for _ in 0..n {
            v = (v<<1) | u32::from((self.data[self.pos/8]>>(7-self.pos%8))&1);
            self.pos += 1;
        }
        Some(v)
    }
    fn skip(&mut self, n: usize) -> Option<()> {
        self.pos = self.pos.checked_add(n)?;
        (self.pos <= self.len*8).then_some(())
    }
    fn se(&mut self) -> Option<i64> {
        let code = i64::from(self.ue()?);
        Some(if code % 2 == 0 { -(code/2) } else { (code+1)/2 })
    }
    fn bit(&mut self) -> Option<bool> { Some(self.read(1)? != 0) }
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.bit()? {
            zeros += 1;
            if zeros > 31 { return None; }
        }
        ((1u32<<zeros)-1).checked_add(self.read(zeros)?)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AvcSps {
    pub profile: u32,
    pub constraints: u32,
    pub level: u32,
    pub sps: u32,
    pub chroma: u32,
    pub separate_colour_plane: bool,
    pub luma_bits: u32,
    pub chroma_bits: u32,
    pub frame_num_bits: u32,
    pub poc_type: u32,
    pub poc_lsb_bits: Option<u32>,
    pub max_refs: u32,
    pub coded_width: u32,
    pub coded_height: u32,
    pub frame_only: bool,
    pub mbaff: bool,
}
fn skip_avc_scaling_list(b: &mut Bits, size: usize) -> Option<()> {
    let mut last = 8i64;
    let mut next = 8i64;
    for _ in 0..size {
        if next != 0 { next = (last + b.se()?).rem_euclid(256); }
        if next != 0 { last = next; }
    }
    Some(())
}
pub(crate) fn avc_sps(nal: &[u8]) -> Option<AvcSps> {
    if nal.first()? & 0x9f != 7 { return None; }
    let mut b = Bits::from_ebsp(&nal[1..])?;
    let profile = b.read(8)?;
    let constraints = b.read(8)?;
    let level = b.read(8)?;
    let sps = b.ue()?;
    if sps > 31 { return None; }
    let (mut chroma, mut separate_colour_plane, mut luma_bits, mut chroma_bits) = (1,false,8,8);
    if matches!(profile, 44|83|86|100|110|118|122|128|134|135|138|139|144|244) {
        chroma = b.ue()?;
        if chroma > 3 { return None; }
        if chroma == 3 { separate_colour_plane = b.bit()?; }
        luma_bits = b.ue()?.checked_add(8)?;
        chroma_bits = b.ue()?.checked_add(8)?;
        if luma_bits > 14 || chroma_bits > 14 { return None; }
        b.bit()?; // qpprime_y_zero_transform_bypass_flag
        if b.bit()? {
            for i in 0..if chroma == 3 {12} else {8} {
                if b.bit()? { skip_avc_scaling_list(&mut b, if i<6 {16} else {64})?; }
            }
        }
    } else if !matches!(profile, 66|77|88) {
        return None; // unknown profile: do not assume baseline syntax
    }
    let frame_num_bits = b.ue()?.checked_add(4)?;
    if frame_num_bits > 16 { return None; }
    let poc_type = b.ue()?;
    let mut poc_lsb_bits = None;
    match poc_type {
        0 => {
            let n = b.ue()?.checked_add(4)?;
            if n > 16 { return None; }
            poc_lsb_bits = Some(n);
        }
        1 => {
            b.bit()?; b.se()?; b.se()?;
            let cycle = b.ue()?;
            if cycle > 255 { return None; }
            for _ in 0..cycle { b.se()?; }
        }
        2 => {}
        _ => return None,
    }
    let max_refs = b.ue()?;
    if max_refs > 16 { return None; }
    b.bit()?; // gaps_in_frame_num_value_allowed_flag
    let coded_width = b.ue()?.checked_add(1)?.checked_mul(16)?;
    let map_height = b.ue()?.checked_add(1)?.checked_mul(16)?;
    let frame_only = b.bit()?;
    let mbaff = if !frame_only { b.bit()? } else { false };
    let coded_height = map_height.checked_mul(if frame_only {1} else {2})?;
    Some(AvcSps {profile,constraints,level,sps,chroma,separate_colour_plane,luma_bits,chroma_bits,
        frame_num_bits,poc_type,poc_lsb_bits,max_refs,coded_width,coded_height,frame_only,mbaff})
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AvcSlice {
    pub first_mb: u32,
    pub slice_type: u32,
    pub pps: u32,
}
pub(crate) fn avc_slice(nal: &[u8]) -> Option<AvcSlice> {
    let kind = *nal.first()? & 31;
    // Data partitions B/C and extension slices do not share this header.
    if nal[0]&0x80 != 0 || !matches!(kind,1|2|5) { return None; }
    let mut b = Bits::from_ebsp(&nal[1..])?;
    let first_mb = b.ue()?;
    let slice_type = b.ue()?;
    let pps = b.ue()?;
    if slice_type > 9 || pps > 255 { return None; }
    Some(AvcSlice {first_mb,slice_type:slice_type%5,pps})
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AvcPps {
    pub pps: u32,
    pub sps: u32,
    pub cabac: bool,
    pub slice_groups: u32,
}
pub(crate) fn avc_pps(nal: &[u8]) -> Option<AvcPps> {
    if nal.first()? & 0x9f != 8 { return None; }
    let mut b = Bits::from_ebsp(&nal[1..])?;
    let pps=b.ue()?;
    let sps=b.ue()?;
    let cabac=b.bit()?;
    b.bit()?; // bottom_field_pic_order_in_frame_present_flag
    let slice_groups=b.ue()?.checked_add(1)?;
    if pps > 255 || sps > 31 || slice_groups > 8 { return None; }
    Some(AvcPps{pps,sps,cabac,slice_groups})
}
fn hevc_kind(nal: &[u8]) -> Option<u8> {
    let first=*nal.first()?;
    let second=*nal.get(1)?;
    // Only base layer; do not interpret multilayer extension headers.
    if first&0x81 != 0 || second&0xf8 != 0 || second&7 == 0 { return None; }
    Some((first>>1)&63)
}
pub(crate) fn hevc_closed_idr_access_unit<'a>(nals: impl IntoIterator<Item=&'a [u8]>) -> bool {
    let (mut saw_vcl, mut idr_only)=(false,true);
    for nal in nals {
        let Some(kind)=hevc_kind(nal) else { return false; };
        if kind<=31 { saw_vcl=true; idr_only &= matches!(kind,19|20); }
    }
    saw_vcl && idr_only
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HevcSps {
    pub vps: u32,
    pub profile_space: u32,
    pub profile: u32,
    pub compatibility: u32,
    pub constraints: u64,
    pub tier: bool,
    pub level: u32,
    pub temporal_id_nested: bool,
    pub sps: u32,
    pub chroma: u32,
    pub separate_colour_plane: bool,
    pub luma_bits: u32,
    pub chroma_bits: u32,
    pub coded_width: u32,
    pub coded_height: u32,
    pub poc_lsb_bits: u32,
    pub temporal_layers: u32,
    pub max_dpb_pictures: u32,
    pub max_reorder_pictures: u32,
    pub ctb_size: u32,
}
pub(crate) fn hevc_sps(nal: &[u8]) -> Option<HevcSps> {
    if hevc_kind(nal)? != 33 { return None; }
    let mut b = Bits::from_ebsp(&nal[2..])?;
    let vps = b.read(4)?;
    let layers_minus_one = b.read(3)?;
    if layers_minus_one > 6 { return None; }
    let temporal_id_nested = b.bit()?;
    let profile_space = b.read(2)?;
    let tier = b.bit()?;
    let profile = b.read(5)?;
    let compatibility = b.read(32)?;
    let constraints = (u64::from(b.read(32)?) << 16) | u64::from(b.read(16)?);
    let level = b.read(8)?;
    let mut flags = [(false,false);7];
    for item in flags.iter_mut().take(layers_minus_one as usize) {
        *item = (b.bit()?,b.bit()?);
    }
    if layers_minus_one>0 { b.skip((8-layers_minus_one as usize)*2)?; }
    for &(profile_present,level_present) in flags.iter().take(layers_minus_one as usize) {
        if profile_present { b.skip(88)?; }
        if level_present { b.skip(8)?; }
    }
    let sps = b.ue()?;
    let chroma = b.ue()?;
    if sps>15 || chroma>3 { return None; }
    let separate_colour_plane = chroma==3 && b.bit()?;
    let coded_width = b.ue()?;
    let coded_height = b.ue()?;
    if coded_width==0 || coded_height==0 { return None; }
    if b.bit()? { for _ in 0..4 { b.ue()?; } } // conformance window
    let luma_bits = b.ue()?.checked_add(8)?;
    let chroma_bits = b.ue()?.checked_add(8)?;
    let poc_lsb_bits = b.ue()?.checked_add(4)?;
    if luma_bits>16 || chroma_bits>16 || poc_lsb_bits>16 { return None; }
    let all_layers = b.bit()?;
    let (mut max_dpb_pictures,mut max_reorder_pictures)=(0,0);
    for _ in if all_layers {0} else {layers_minus_one}..=layers_minus_one {
        let dpb = b.ue()?.checked_add(1)?;
        let reorder = b.ue()?;
        b.ue()?; // max_latency_increase_plus1
        if dpb>16 || reorder>=dpb { return None; }
        max_dpb_pictures=max_dpb_pictures.max(dpb);
        max_reorder_pictures=max_reorder_pictures.max(reorder);
    }
    let min_cb_log2 = b.ue()?.checked_add(3)?;
    let ctb_log2 = min_cb_log2.checked_add(b.ue()?)?;
    if min_cb_log2>6 || !(4..=6).contains(&ctb_log2) { return None; }
    let ctb_size=1u32<<ctb_log2;
    Some(HevcSps {vps,profile_space,profile,compatibility,constraints,tier,level,temporal_id_nested,sps,chroma,separate_colour_plane,luma_bits,chroma_bits,
        coded_width,coded_height,poc_lsb_bits,temporal_layers:layers_minus_one+1,max_dpb_pictures,max_reorder_pictures,ctb_size})
}
pub(crate) fn hevc_vps_id(nal: &[u8]) -> Option<u32> {
    if hevc_kind(nal)? != 32 { return None; }
    Some(Bits::from_ebsp(&nal[2..])?.read(4)?)
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HevcSlice { pub first: bool, pub pps: u32 }
pub(crate) fn hevc_slice(nal: &[u8]) -> Option<HevcSlice> {
    let kind=hevc_kind(nal)?;
    if kind > 31 { return None; }
    let mut b=Bits::from_ebsp(&nal[2..])?;
    let first=b.bit()?;
    if (16..=23).contains(&kind) { b.bit()?; }
    let pps=b.ue()?;
    if pps > 63 { return None; }
    Some(HevcSlice{first,pps})
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HevcPps {
    pub pps:u32,
    pub sps:u32,
    pub dependent_segments:bool,
    pub wavefront:bool,
    pub tiles: Option<(u32,u32)>,
}
pub(crate) fn hevc_pps(nal:&[u8])->Option<HevcPps> {
    if hevc_kind(nal)? != 34 { return None; }
    let mut b=Bits::from_ebsp(&nal[2..])?;
    let pps=b.ue()?;
    let sps=b.ue()?;
    if pps>63 || sps>15 { return None; }
    let dependent_segments=b.bit()?;
    b.bit()?; // output flag present
    b.read(3)?; // extra slice header bits
    b.read(2)?; // sign data hiding, CABAC init
    b.ue()?; b.ue()?; // reference list defaults
    b.ue()?; // signed init QP has same codeword as ue
    b.read(2)?; // constrained intra prediction, transform skip
    if b.bit()? { b.ue()?; } // CU QP delta depth
    b.ue()?; b.ue()?; // signed chroma offsets
    b.read(4)?; // slice chroma offsets, weighted pred, weighted bipred, transquant bypass
    let tiled=b.bit()?;
    let wavefront=b.bit()?;
    let tiles=if tiled {
        let cols=b.ue()?.checked_add(1)?;
        let rows=b.ue()?.checked_add(1)?;
        if cols>20 || rows>22 { return None; }
        Some((cols,rows))
    } else {None};
    Some(HevcPps{pps,sps,dependent_segments,wavefront,tiles})
}

#[derive(Default, Debug)]
pub(crate) struct Topology {
    pub parsed_slices:u64,
    pub unknown_slices:u64,
    pub nonfirst_slices:u64,
    pub avc_b_slices:u64,
    pub max_first_mb:u32,
}
impl Topology {
    pub(crate) fn observe(&mut self,hevc:bool,nal:&[u8]) {
        let Some(&first)=nal.first() else {return};
        let kind=if hevc {(first>>1)&63} else {first&31};
        if if hevc {kind>31} else {!(1..=5).contains(&kind)} {return;}
        let parsed=if hevc {
            hevc_slice(nal).map(|s| (!s.first,false,0))
        } else {
            avc_slice(nal).map(|s| (s.first_mb!=0,s.slice_type==1,s.first_mb))
        };
        if let Some((nonfirst,b,mb))=parsed {
            self.parsed_slices=self.parsed_slices.saturating_add(1);
            self.nonfirst_slices=self.nonfirst_slices.saturating_add(u64::from(nonfirst));
            self.avc_b_slices=self.avc_b_slices.saturating_add(u64::from(b));
            self.max_first_mb=self.max_first_mb.max(mb);
        } else { self.unknown_slices=self.unknown_slices.saturating_add(1); }
    }
}
pub(crate) fn log_parameter_set(hevc:bool,nal:&[u8]) {
    let Some(&first)=nal.first() else {return};
    if hevc {
        if hevc_kind(nal)==Some(34) {eprintln!("video_wire_hevc_pps: {:?}",hevc_pps(nal));}
        if hevc_kind(nal)==Some(33) {
            eprintln!("video_wire_hevc_sps: {:?}",hevc_sps(nal));
        }
    } else {
        if first&0x9f==8 {eprintln!("video_wire_avc_pps: {:?}",avc_pps(nal));}
        if first&0x9f==7 {
            eprintln!("video_wire_avc_sps: {:?}",avc_sps(nal));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn avc_prefixes() {
        // ue(0), ue(1), ue(0): first MB, B slice, PPS 0.
        assert_eq!(avc_slice(&[0x41,0b1010_1100]),Some(AvcSlice{first_mb:0,slice_type:1,pps:0}));
        // ue(3), ue(2), ue(1)
        assert_eq!(avc_slice(&[0x41,0b0010_0011,0b0101_0000]),Some(AvcSlice{first_mb:3,slice_type:2,pps:1}));
        assert!(avc_slice(&[0x43,0xff]).is_none());
        assert!(avc_slice(&[0x41]).is_none());
        assert_eq!(avc_pps(&[0x68,0b1110_1100]),Some(AvcPps{pps:0,sps:0,cabac:true,slice_groups:1}));
    }
    #[test]
    fn hevc_prefixes_and_real_pps() {
        assert_eq!(hevc_slice(&[40,1,0b1011_0000]),Some(HevcSlice{first:true,pps:0}));
        assert_eq!(hevc_slice(&[2,1,0b0100_0000]),Some(HevcSlice{first:false,pps:0}));
        assert!(hevc_slice(&[2,0,0xff]).is_none());
        assert!(hevc_slice(&[2,9,0xff]).is_none());
        assert_eq!(hevc_pps(&[0x44,1,0xc0,0x71,0x81,0x12]),Some(HevcPps{pps:0,sps:0,dependent_segments:false,wavefront:false,tiles:None}));
    }
    #[test]
    fn hevc_random_access_requires_all_vcl_to_be_closed_idr() {
        let idr=[40u8,1,0]; let sei=[78u8,1,0]; let cra=[42u8,1,0]; let trail=[2u8,1,0];
        assert!(hevc_closed_idr_access_unit([idr.as_slice(),sei.as_slice(),idr.as_slice()]));
        assert!(hevc_closed_idr_access_unit([idr.as_slice(),[0x26,1,0].as_slice()]));
        assert!(!hevc_closed_idr_access_unit([cra.as_slice()]));
        assert!(!hevc_closed_idr_access_unit([idr.as_slice(),trail.as_slice()]));
        assert!(!hevc_closed_idr_access_unit([sei.as_slice()]));
    }
    #[test]
    fn hevc_sps_from_native_decode_fixture() {
        let hex = "42010101600000030090000003000003001ea020810596e92930bc05a020000003002000000303c1";
        let bytes: Vec<u8>=(0..hex.len()).step_by(2).map(|i|u8::from_str_radix(&hex[i..i+2],16).unwrap()).collect();
        let s=hevc_sps(&bytes).unwrap();
        assert_eq!((s.profile,s.chroma,s.luma_bits,s.chroma_bits,s.coded_width,s.coded_height),(1,1,8,8,64,64));
        assert_eq!(s.max_reorder_pictures,0);
        assert!(matches!(s.ctb_size,16|32|64));
        for len in 0..10 { assert!(hevc_sps(&bytes[..len]).is_none()); }
    }
    #[test]
    fn avc_baseline_sps_prefix() {
        // Original constructed baseline prefix: 40x30 macroblocks, one reference.
        let mut bits=Vec::new();
        let mut put=|n:u32,width:usize| { for i in (0..width).rev() { bits.push(((n>>i)&1) as u8); } };
        put(66,8); put(0,8); put(30,8);
        // SPS id=0, log2 frame num minus4=0, POC type=0, log2 POC minus4=0.
        put(0b1111,4);
        put(0b010,3); // max_num_ref_frames=1
        put(0,1); // no frame num gaps
        put(40,11); // ue(39)
        put(30,9); // ue(29)
        put(1,1); // frame_mbs_only
        drop(put);
        while bits.len()%8!=0 { bits.push(0); }
        let mut nal=vec![0x67];
        for chunk in bits.chunks(8) { nal.push(chunk.iter().fold(0u8,|v,&b|(v<<1)|b)); }
        let s=avc_sps(&nal).unwrap();
        assert_eq!((s.profile,s.coded_width,s.coded_height,s.max_refs,s.poc_lsb_bits),(66,640,480,1,Some(4)));
        assert!(s.frame_only && !s.mbaff);
        assert!(avc_sps(&nal[..4]).is_none());
    }

    #[test]
    fn malformed_and_bounded() {
        assert!(Bits::from_ebsp(&[0,0,3,4]).is_none());
        assert!(Bits::from_ebsp(&[0,0,3]).is_none());
        assert_eq!(Bits::from_ebsp(&[0,0,3,1]).unwrap().len,3);
        assert!(avc_slice(&[0x41,0,0,0,0,0]).is_none());
        let mut t=Topology::default();
        t.observe(false,&[0x41,0b1010_1100]);
        t.observe(false,&[0x43,0xff]);
        t.observe(true,&[2,1,0b0100_0000]);
        assert_eq!((t.parsed_slices,t.unknown_slices,t.nonfirst_slices,t.avc_b_slices),(2,1,1,1));
    }
}
