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
            // SPS begins with vps id, max sublayers, nesting, profile space/tier/idc.
            let info=Bits::from_ebsp(&nal[2..]).and_then(|mut b| {
                b.read(8)?;
                let profile=b.read(8)?;
                b.read(32)?; b.read(32)?; b.read(16)?;
                Some((profile&31,(profile>>5)&1,b.read(8)?))
            });
            eprintln!("video_wire_hevc_sps: profile_idc_tier_level={info:?}");
        }
    } else {
        if first&0x9f==8 {eprintln!("video_wire_avc_pps: {:?}",avc_pps(nal));}
        if first&0x9f==7 {
            let info=Bits::from_ebsp(&nal[1..]).and_then(|mut b| Some((b.read(8)?,b.read(8)?,b.read(8)?)));
            eprintln!("video_wire_avc_sps: profile_constraints_level={info:?}");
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
