//! Experimental, offline-only H.264 bottom-strip bitstream splicing diagnostics.
//!
//! This module explores whether a single-slice Baseline / Constrained-Baseline
//! CarPlay frame can have a pre-encoded bottom widget slice appended without a
//! full decode and re-encode. It is deliberately pure and decoupled from the
//! live proxy: raw CarPlay passthrough remains the default and no runtime path
//! calls the splice helper.
//!
//! # Experimental modes
//!
//! [`experimental_splice_mode`] is gated behind `CATPLAY_BITSTREAM_SPLICE`:
//!
//! * unset, `0`, or any unknown value -> [`ExperimentalSpliceMode::Off`]
//! * `diagnostics` -> [`ExperimentalSpliceMode::DiagnosticsOnly`]
//! * `1`, `bottom-strip`, or `splice` -> [`ExperimentalSpliceMode::BottomStripExperimental`]
//!
//! Even with the flag enabled this module only exposes analysis and unspliced
//! helper functions; wiring it into the live passthrough requires a separate,
//! explicit change.
//!
//! # What is accepted for splicing
//!
//! The prototype is intentionally strict:
//!
//! * Baseline profile (`profile_idc == 66`), CAVLC only, 4:2:0 8-bit progressive
//! * no frame cropping (16-pixel macroblock-aligned width and height)
//! * a single I slice starting at macroblock 0, with `deblocking_filter_control_present_flag`
//!   set and slice `disable_deblocking_filter_idc == 1`
//! * valid SPS/PPS references and bounded, non-truncated NAL syntax
//!
//! Any mismatch returns `Err(reasons)` from [`splice_bottom_strip`] so a caller
//! can cleanly fall back to passthrough. The iPhone/top slice NAL is copied
//! byte-for-byte; only the widget slice header is rewritten, with emulation
//! prevention bytes regenerated for the modified RBSP.

use serde::Serialize;

/// Environment variable used to opt into the offline experiment.
pub const BITSTREAM_SPLICE_ENV: &str = "CATPLAY_BITSTREAM_SPLICE";

const MAX_NAL_UNITS: usize = 1024;
const MAX_PARAMETER_SETS: usize = 64;
const MAX_RBSP_BYTES: usize = 4 * 1024 * 1024;
const MAX_UE_LEADING_ZEROS: u32 = 16;
const MAX_FRAME_MBS_DIMENSION: u32 = 1024;
const MAX_REF_FRAMES: u32 = 32;
const MAX_LOOP_ITERATIONS: usize = 256;

const NAL_TYPE_IDR_SLICE: u8 = 5;
const NAL_TYPE_NON_IDR_SLICE: u8 = 1;
const NAL_TYPE_SPS: u8 = 7;
const NAL_TYPE_PPS: u8 = 8;

const PROFILE_BASELINE: u8 = 66;
const SLICE_TYPE_I: u32 = 2;

/// Experimental operating modes. Default is [`ExperimentalSpliceMode::Off`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExperimentalSpliceMode {
    /// Disabled; diagnostics and splicing are both off.
    Off,
    /// Only compatibility diagnostics may be requested.
    DiagnosticsOnly,
    /// Experimental bottom-strip splicing helpers may be used offline.
    BottomStripExperimental,
}

/// Read the experimental mode from `CATPLAY_BITSTREAM_SPLICE`.
pub fn experimental_splice_mode() -> ExperimentalSpliceMode {
    experimental_splice_mode_from_value(std::env::var(BITSTREAM_SPLICE_ENV).ok().as_deref())
}

/// Pure parser for the experimental flag value.
pub fn experimental_splice_mode_from_value(value: Option<&str>) -> ExperimentalSpliceMode {
    match value {
        Some("1") | Some("bottom-strip") | Some("splice") => ExperimentalSpliceMode::BottomStripExperimental,
        Some("diagnostics") | Some("diagnostics-only") => ExperimentalSpliceMode::DiagnosticsOnly,
        _ => ExperimentalSpliceMode::Off,
    }
}

/// True when the opt-in flag is set to anything other than off.
pub fn bitstream_splice_enabled() -> bool {
    experimental_splice_mode() != ExperimentalSpliceMode::Off
}

/// Entropy coding mode signaled by the PPS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EntropyCoding {
    Cavlc,
    Cabac,
}

/// Bounded incompatibility reasons emitted by the diagnostics and splice gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SpliceIncompatReason {
    MissingSpsPps,
    MalformedNal,
    UnsupportedProfile,
    UnsupportedChroma,
    UnsupportedBitDepth,
    UnsupportedSps,
    UnsupportedPps,
    CabacUnsupported,
    DeblockingNotDisabled,
    HeightNotMbAligned,
    WidthNotMbAligned,
    NonZeroCrop,
    MultipleSlices,
    NoSlices,
    UnsupportedSliceType,
    InterlacedUnsupported,
    SliceMismatch,
    ParameterSetMismatch,
    ExceedsLevelFrameSize,
}

/// Recommendation for how the caller should handle a diagnosed stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SpliceRecommendation {
    BottomStripSplice,
    ZeroCopyNv12,
    PassthroughOnly,
}

/// Compact, PII-free compatibility diagnostic for one Annex-B access unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BitstreamSpliceCompat {
    pub compatible: bool,
    pub reasons: Vec<SpliceIncompatReason>,
    pub profile_idc: Option<u8>,
    pub level_idc: Option<u8>,
    pub width_px: Option<u32>,
    pub height_px: Option<u32>,
    pub entropy_coding: Option<EntropyCoding>,
    pub deblocking_idc: Option<u8>,
    pub num_ref_frames: Option<u32>,
    pub max_widget_rows_mb: u32,
    pub mode: SpliceRecommendation,
}

/// Result of a successful bottom-strip splice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplicedBottomStrip {
    /// Complete Annex-B access unit: combined SPS, PPS, untouched top slice,
    /// rewritten bottom widget slice.
    pub annex_b: Vec<u8>,
    pub width_px: u32,
    pub height_px: u32,
    pub top_height_px: u32,
    pub strip_height_px: u32,
    /// Macroblock index written into the widget slice header.
    pub widget_first_mb: u32,
    pub frame_num: u32,
    pub idr_pic_id: Option<u32>,
}

// ---------------------------------------------------------------------------
// NAL splitting, EBSP/RBSP handling and bit I/O
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NalUnit<'a> {
    /// NAL bytes including the one-byte NAL header, without start code.
    bytes: &'a [u8],
}

impl<'a> NalUnit<'a> {
    fn header(self) -> u8 {
        self.bytes.first().copied().unwrap_or(0)
    }

    fn nal_type(self) -> u8 {
        self.header() & 0x1f
    }

    fn nal_ref_idc(self) -> u8 {
        (self.header() >> 5) & 0x03
    }

    fn ebsp_payload(self) -> &'a [u8] {
        self.bytes.get(1..).unwrap_or(&[])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParseError {
    Empty,
    MissingStartCode,
    EmptyNal,
    ForbiddenBit,
    Truncated,
    InvalidValue,
    MissingParameterSet,
    TooLarge,
}

fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    if from >= data.len() {
        return None;
    }
    let mut index = from;
    while index.checked_add(3)? <= data.len() {
        if data.get(index) == Some(&0) && data.get(index + 1) == Some(&0) {
            if data.get(index + 2) == Some(&1) {
                if index > from && data.get(index - 1) == Some(&0) {
                    return Some((index - 1, 4));
                }
                return Some((index, 3));
            }
            if data.get(index + 2) == Some(&0) && data.get(index + 3) == Some(&1) {
                return Some((index, 4));
            }
        }
        index += 1;
    }
    None
}

fn split_annex_b(data: &[u8]) -> Result<Vec<NalUnit<'_>>, ParseError> {
    if data.is_empty() {
        return Err(ParseError::Empty);
    }
    if data.len() > MAX_RBSP_BYTES * 4 {
        return Err(ParseError::TooLarge);
    }
    let (mut start, mut start_code_len) = find_start_code(data, 0).ok_or(ParseError::MissingStartCode)?;
    let leading = data.get(..start).unwrap_or(&[]);
    if leading.iter().any(|&byte| byte != 0) {
        return Err(ParseError::MissingStartCode);
    }
    let mut nals = Vec::new();
    loop {
        if nals.len() >= MAX_NAL_UNITS {
            return Err(ParseError::TooLarge);
        }
        let payload_start = start.checked_add(start_code_len).ok_or(ParseError::InvalidValue)?;
        let next = find_start_code(data, payload_start);
        let end = next.map_or(data.len(), |(next_start, _)| next_start);
        let bytes = data.get(payload_start..end).ok_or(ParseError::InvalidValue)?;
        let Some(&header) = bytes.first() else {
            return Err(ParseError::EmptyNal);
        };
        if header & 0x80 != 0 {
            return Err(ParseError::ForbiddenBit);
        }
        nals.push(NalUnit { bytes });
        match next {
            Some((next_start, next_len)) => {
                start = next_start;
                start_code_len = next_len;
            }
            None => break,
        }
    }
    Ok(nals)
}

fn rbsp_from_ebsp(ebsp: &[u8]) -> Result<Vec<u8>, ParseError> {
    if ebsp.len() > MAX_RBSP_BYTES {
        return Err(ParseError::TooLarge);
    }
    let mut rbsp = Vec::with_capacity(ebsp.len());
    let mut zeros = 0u8;
    let mut escaped = false;
    for &byte in ebsp {
        if !escaped && zeros >= 2 && byte == 0x03 {
            escaped = true;
            zeros = 0;
            continue;
        }
        if !escaped && zeros >= 2 && byte <= 0x02 {
            // A start code or an invalid unescaped sequence cannot occur inside
            // a NAL payload; treat it as malformed rather than guessing.
            return Err(ParseError::InvalidValue);
        }
        escaped = false;
        rbsp.push(byte);
        if byte == 0 {
            zeros = zeros.saturating_add(1).min(2);
        } else {
            zeros = 0;
        }
    }
    Ok(rbsp)
}

fn ebsp_from_rbsp(rbsp: &[u8]) -> Result<Vec<u8>, ParseError> {
    if rbsp.len() > MAX_RBSP_BYTES {
        return Err(ParseError::TooLarge);
    }
    let mut ebsp = Vec::with_capacity(rbsp.len() + rbsp.len() / 16 + 4);
    let mut zeros = 0u8;
    for &byte in rbsp {
        if zeros >= 2 && byte <= 0x03 {
            ebsp.push(0x03);
            zeros = 0;
        }
        ebsp.push(byte);
        if byte == 0 {
            zeros = zeros.saturating_add(1).min(2);
        } else {
            zeros = 0;
        }
    }
    Ok(ebsp)
}

#[derive(Debug, Clone)]
struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Result<u32, ParseError> {
        let byte = self.data.get(self.bit_pos / 8).copied().ok_or(ParseError::Truncated)?;
        let shift = 7u8.saturating_sub((self.bit_pos % 8) as u8);
        let bit = u32::from((byte >> shift) & 1);
        self.bit_pos = self.bit_pos.checked_add(1).ok_or(ParseError::InvalidValue)?;
        Ok(bit)
    }

    fn read_bits(&mut self, count: u32) -> Result<u32, ParseError> {
        if count > 32 {
            return Err(ParseError::InvalidValue);
        }
        let mut value = 0u32;
        for _ in 0..count {
            value = value.checked_shl(1).ok_or(ParseError::InvalidValue)? | self.read_bit()?;
        }
        Ok(value)
    }

    fn read_ue(&mut self) -> Result<u32, ParseError> {
        let mut leading = 0u32;
        while self.read_bit()? == 0 {
            leading = leading.checked_add(1).ok_or(ParseError::InvalidValue)?;
            if leading > MAX_UE_LEADING_ZEROS {
                return Err(ParseError::InvalidValue);
            }
        }
        if leading == 0 {
            return Ok(0);
        }
        let suffix = self.read_bits(leading)?;
        let base = 1u32.checked_shl(leading).ok_or(ParseError::InvalidValue)?;
        base.checked_sub(1).and_then(|value| value.checked_add(suffix)).ok_or(ParseError::InvalidValue)
    }

    fn read_se(&mut self) -> Result<i32, ParseError> {
        let code = self.read_ue()?;
        let value = if code & 1 == 1 {
            i64::from((code >> 1).checked_add(1).ok_or(ParseError::InvalidValue)?)
        } else {
            -i64::from(code >> 1)
        };
        i32::try_from(value).map_err(|_| ParseError::InvalidValue)
    }
}

#[derive(Debug, Default)]
struct BitWriter {
    bytes: Vec<u8>,
    bit_len: usize,
}

impl BitWriter {
    fn new() -> Self {
        Self { bytes: Vec::new(), bit_len: 0 }
    }

    fn write_bit(&mut self, bit: bool) -> Result<(), ParseError> {
        let byte_index = self.bit_len / 8;
        let bit_in_byte = self.bit_len % 8;
        if self.bytes.len() == byte_index {
            if self.bytes.len() >= MAX_RBSP_BYTES {
                return Err(ParseError::TooLarge);
            }
            self.bytes.push(0);
        }
        if let Some(byte) = self.bytes.get_mut(byte_index) {
            if bit {
                let shift = 7u8.saturating_sub(bit_in_byte as u8);
                *byte |= 1u8 << shift;
            }
        } else {
            return Err(ParseError::InvalidValue);
        }
        self.bit_len = self.bit_len.checked_add(1).ok_or(ParseError::InvalidValue)?;
        Ok(())
    }

    fn write_bits(&mut self, value: u32, count: u32) -> Result<(), ParseError> {
        if count > 32 {
            return Err(ParseError::InvalidValue);
        }
        for shift in (0..count).rev() {
            self.write_bit((value >> shift) & 1 == 1)?;
        }
        Ok(())
    }

    fn write_ue(&mut self, value: u32) -> Result<(), ParseError> {
        let code = value.checked_add(1).ok_or(ParseError::InvalidValue)?;
        let bits = 32u32.saturating_sub(code.leading_zeros());
        let leading = bits.saturating_sub(1);
        if leading > MAX_UE_LEADING_ZEROS {
            return Err(ParseError::InvalidValue);
        }
        for _ in 0..leading {
            self.write_bit(false)?;
        }
        self.write_bits(code, bits)
    }

    fn copy_bits_from(&mut self, source: &[u8], start_bit: usize, end_bit: usize) -> Result<(), ParseError> {
        let source_bits = source.len().saturating_mul(8);
        if start_bit > end_bit || end_bit > source_bits {
            return Err(ParseError::InvalidValue);
        }
        for bit_pos in start_bit..end_bit {
            let byte = source.get(bit_pos / 8).copied().ok_or(ParseError::InvalidValue)?;
            let shift = 7u8.saturating_sub((bit_pos % 8) as u8);
            self.write_bit((byte >> shift) & 1 == 1)?;
        }
        Ok(())
    }

    fn align_zero(&mut self) -> Result<(), ParseError> {
        while self.bit_len % 8 != 0 {
            self.write_bit(false)?;
        }
        Ok(())
    }

    fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

/// Number of meaningful RBSP bits, excluding zero padding after the trailing
/// `rbsp_stop_one_bit`.
fn meaningful_rbsp_bits(rbsp: &[u8]) -> usize {
    let mut end = rbsp.len();
    while end > 0 && rbsp.get(end - 1) == Some(&0) {
        end -= 1;
    }
    if end == 0 {
        return rbsp.len().saturating_mul(8);
    }
    let last = rbsp.get(end - 1).copied().unwrap_or(0);
    let trailing_zeros = last.trailing_zeros() as usize;
    end.saturating_mul(8).saturating_sub(trailing_zeros)
}

// ---------------------------------------------------------------------------
// Parsed parameter sets and slices
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ParsedSps {
    nal_header: u8,
    rbsp: Vec<u8>,
    profile_idc: u8,
    constraint_flags: u8,
    level_idc: u8,
    sps_id: u32,
    chroma_format_idc: u32,
    separate_colour_plane_flag: bool,
    bit_depth_luma_minus8: u32,
    bit_depth_chroma_minus8: u32,
    scaling_matrix_present: bool,
    log2_max_frame_num_minus4: u32,
    pic_order_cnt_type: u32,
    log2_max_pic_order_cnt_lsb_minus4: u32,
    delta_pic_order_always_zero_flag: bool,
    max_num_ref_frames: u32,
    gaps_in_frame_num_value_allowed_flag: bool,
    pic_width_in_mbs: u32,
    pic_height_in_map_units: u32,
    frame_mbs_only_flag: bool,
    direct_8x8_inference_flag: bool,
    crop_left: u32,
    crop_right: u32,
    crop_top: u32,
    crop_bottom: u32,
    vui_parameters_present_flag: bool,
    width_px: u32,
    height_px: u32,
    frame_height_mbs: u32,
    height_field_start_bit: usize,
    height_field_end_bit: usize,
    meaningful_bits: usize,
}

impl ParsedSps {
    fn frame_num_bits(&self) -> u32 {
        self.log2_max_frame_num_minus4.saturating_add(4)
    }

    fn poc_lsb_bits(&self) -> u32 {
        self.log2_max_pic_order_cnt_lsb_minus4.saturating_add(4)
    }

    fn has_crop(&self) -> bool {
        self.crop_left != 0 || self.crop_right != 0 || self.crop_top != 0 || self.crop_bottom != 0
    }

    fn same_parameters_except_height(&self, other: &Self) -> bool {
        self.profile_idc == other.profile_idc
            && self.constraint_flags == other.constraint_flags
            && self.level_idc == other.level_idc
            && self.sps_id == other.sps_id
            && self.chroma_format_idc == other.chroma_format_idc
            && self.separate_colour_plane_flag == other.separate_colour_plane_flag
            && self.bit_depth_luma_minus8 == other.bit_depth_luma_minus8
            && self.bit_depth_chroma_minus8 == other.bit_depth_chroma_minus8
            && self.scaling_matrix_present == other.scaling_matrix_present
            && self.log2_max_frame_num_minus4 == other.log2_max_frame_num_minus4
            && self.pic_order_cnt_type == other.pic_order_cnt_type
            && self.log2_max_pic_order_cnt_lsb_minus4 == other.log2_max_pic_order_cnt_lsb_minus4
            && self.delta_pic_order_always_zero_flag == other.delta_pic_order_always_zero_flag
            && self.max_num_ref_frames == other.max_num_ref_frames
            && self.gaps_in_frame_num_value_allowed_flag == other.gaps_in_frame_num_value_allowed_flag
            && self.pic_width_in_mbs == other.pic_width_in_mbs
            && self.frame_mbs_only_flag == other.frame_mbs_only_flag
            && self.direct_8x8_inference_flag == other.direct_8x8_inference_flag
            && self.crop_left == other.crop_left
            && self.crop_right == other.crop_right
            && self.crop_top == other.crop_top
            && self.crop_bottom == other.crop_bottom
            && self.vui_parameters_present_flag == other.vui_parameters_present_flag
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedPps {
    nal_header: u8,
    rbsp: Vec<u8>,
    pps_id: u32,
    sps_id: u32,
    entropy_coding_mode_flag: bool,
    bottom_field_pic_order_in_frame_present_flag: bool,
    num_slice_groups_minus1: u32,
    num_ref_idx_l0_default_active_minus1: u32,
    num_ref_idx_l1_default_active_minus1: u32,
    weighted_pred_flag: bool,
    weighted_bipred_idc: u32,
    deblocking_filter_control_present_flag: bool,
    constrained_intra_pred_flag: bool,
    redundant_pic_cnt_present_flag: bool,
}

impl ParsedPps {
    fn same_parameters(&self, other: &Self) -> bool {
        *self == *other
    }
}

#[derive(Debug, Clone)]
struct ParsedSlice {
    nal_header: u8,
    nal_unit_type: u8,
    nal_ref_idc: u8,
    rbsp: Vec<u8>,
    first_mb_in_slice: u32,
    slice_type: u32,
    pps_id: u32,
    frame_num: u32,
    idr_pic_id: Option<u32>,
    field_pic_flag: bool,
    pic_order_cnt_lsb: Option<u32>,
    delta_pic_order_cnt_bottom: Option<i32>,
    disable_deblocking_filter_idc: Option<u32>,
    deblocking_start_bit: Option<usize>,
    deblocking_end_bit: Option<usize>,
    first_mb_end_bit: usize,
    frame_num_start_bit: usize,
    frame_num_end_bit: usize,
    tail_start_bit: usize,
    meaningful_bits: usize,
}

fn skip_scaling_list(reader: &mut BitReader<'_>, size: usize) -> Result<(), ParseError> {
    let mut last_scale = 8i32;
    let mut next_scale = 8i32;
    for _ in 0..size {
        if next_scale != 0 {
            let delta_scale = reader.read_se()?;
            next_scale = last_scale.checked_add(delta_scale).ok_or(ParseError::InvalidValue)?;
            if !(-128..=127).contains(&next_scale) {
                return Err(ParseError::InvalidValue);
            }
        }
        if next_scale != 0 {
            last_scale = next_scale;
        }
    }
    Ok(())
}

fn parse_sps_nal(nal: NalUnit<'_>) -> Result<ParsedSps, ParseError> {
    if nal.nal_type() != NAL_TYPE_SPS {
        return Err(ParseError::InvalidValue);
    }
    let rbsp = rbsp_from_ebsp(nal.ebsp_payload())?;
    if rbsp.len() < 4 {
        return Err(ParseError::Truncated);
    }
    let mut reader = BitReader::new(&rbsp);
    let profile_idc = u8::try_from(reader.read_bits(8)?).map_err(|_| ParseError::InvalidValue)?;
    let constraint_flags = u8::try_from(reader.read_bits(8)?).map_err(|_| ParseError::InvalidValue)?;
    let level_idc = u8::try_from(reader.read_bits(8)?).map_err(|_| ParseError::InvalidValue)?;
    let sps_id = reader.read_ue()?;
    if sps_id > 31 {
        return Err(ParseError::InvalidValue);
    }

    let high_profile = matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    );
    let (chroma_format_idc, separate_colour_plane_flag, bit_depth_luma_minus8, bit_depth_chroma_minus8, scaling_matrix_present) =
        if high_profile {
            let chroma_format_idc = reader.read_ue()?;
            if chroma_format_idc > 3 {
                return Err(ParseError::InvalidValue);
            }
            let separate_colour_plane_flag = if chroma_format_idc == 3 { reader.read_bit()? == 1 } else { false };
            let bit_depth_luma_minus8 = reader.read_ue()?;
            let bit_depth_chroma_minus8 = reader.read_ue()?;
            if bit_depth_luma_minus8 > 6 || bit_depth_chroma_minus8 > 6 {
                return Err(ParseError::InvalidValue);
            }
            let _qpprime_y_zero_transform_bypass_flag = reader.read_bit()?;
            let scaling_matrix_present = reader.read_bit()? == 1;
            if scaling_matrix_present {
                let list_count = if chroma_format_idc != 3 { 8 } else { 12 };
                for index in 0..list_count {
                    let present = reader.read_bit()? == 1;
                    if present {
                        let size = if index < 6 { 16 } else { 64 };
                        skip_scaling_list(&mut reader, size)?;
                    }
                }
            }
            (chroma_format_idc, separate_colour_plane_flag, bit_depth_luma_minus8, bit_depth_chroma_minus8, scaling_matrix_present)
        } else {
            (1, false, 0, 0, false)
        };

    let log2_max_frame_num_minus4 = reader.read_ue()?;
    if log2_max_frame_num_minus4 > 12 {
        return Err(ParseError::InvalidValue);
    }
    let pic_order_cnt_type = reader.read_ue()?;
    let mut log2_max_pic_order_cnt_lsb_minus4 = 0;
    let mut delta_pic_order_always_zero_flag = false;
    match pic_order_cnt_type {
        0 => {
            log2_max_pic_order_cnt_lsb_minus4 = reader.read_ue()?;
            if log2_max_pic_order_cnt_lsb_minus4 > 12 {
                return Err(ParseError::InvalidValue);
            }
        }
        1 => {
            delta_pic_order_always_zero_flag = reader.read_bit()? == 1;
            let _offset_for_non_ref_pic = reader.read_se()?;
            let _offset_for_top_to_bottom_field = reader.read_se()?;
            let cycle = reader.read_ue()?;
            if cycle > 255 {
                return Err(ParseError::InvalidValue);
            }
            for _ in 0..cycle {
                let _ = reader.read_se()?;
            }
        }
        2 => {}
        _ => return Err(ParseError::InvalidValue),
    }

    let max_num_ref_frames = reader.read_ue()?;
    if max_num_ref_frames > MAX_REF_FRAMES {
        return Err(ParseError::InvalidValue);
    }
    let gaps_in_frame_num_value_allowed_flag = reader.read_bit()? == 1;
    let pic_width_in_mbs_minus1 = reader.read_ue()?;
    let pic_width_in_mbs = pic_width_in_mbs_minus1.checked_add(1).ok_or(ParseError::InvalidValue)?;
    if pic_width_in_mbs > MAX_FRAME_MBS_DIMENSION {
        return Err(ParseError::InvalidValue);
    }
    let height_field_start_bit = reader.bit_pos;
    let pic_height_in_map_units_minus1 = reader.read_ue()?;
    let height_field_end_bit = reader.bit_pos;
    let pic_height_in_map_units = pic_height_in_map_units_minus1.checked_add(1).ok_or(ParseError::InvalidValue)?;
    if pic_height_in_map_units > MAX_FRAME_MBS_DIMENSION {
        return Err(ParseError::InvalidValue);
    }
    let frame_mbs_only_flag = reader.read_bit()? == 1;
    if !frame_mbs_only_flag {
        let _mb_adaptive_frame_field_flag = reader.read_bit()?;
    }
    let direct_8x8_inference_flag = reader.read_bit()? == 1;
    let frame_cropping_flag = reader.read_bit()? == 1;
    let (crop_left, crop_right, crop_top, crop_bottom) = if frame_cropping_flag {
        (reader.read_ue()?, reader.read_ue()?, reader.read_ue()?, reader.read_ue()?)
    } else {
        (0, 0, 0, 0)
    };
    let vui_parameters_present_flag = reader.read_bit()? == 1;

    let frame_height_mbs = pic_height_in_map_units
        .checked_mul(2u32.saturating_sub(u32::from(frame_mbs_only_flag)))
        .ok_or(ParseError::InvalidValue)?;
    let (crop_unit_x, crop_unit_y) = if separate_colour_plane_flag || chroma_format_idc == 0 {
        (1u32, 2u32.saturating_sub(u32::from(frame_mbs_only_flag)))
    } else {
        match chroma_format_idc {
            1 => (2, 2u32.saturating_mul(2u32.saturating_sub(u32::from(frame_mbs_only_flag)))),
            2 => (2, 2u32.saturating_sub(u32::from(frame_mbs_only_flag))),
            3 => (1, 2u32.saturating_sub(u32::from(frame_mbs_only_flag))),
            _ => return Err(ParseError::InvalidValue),
        }
    };
    let coded_width = pic_width_in_mbs.checked_mul(16).ok_or(ParseError::InvalidValue)?;
    let coded_height = frame_height_mbs.checked_mul(16).ok_or(ParseError::InvalidValue)?;
    let horizontal_crop = crop_left
        .checked_add(crop_right)
        .and_then(|value| value.checked_mul(crop_unit_x))
        .ok_or(ParseError::InvalidValue)?;
    let vertical_crop = crop_top
        .checked_add(crop_bottom)
        .and_then(|value| value.checked_mul(crop_unit_y))
        .ok_or(ParseError::InvalidValue)?;
    let width_px = coded_width.checked_sub(horizontal_crop).ok_or(ParseError::InvalidValue)?;
    let height_px = coded_height.checked_sub(vertical_crop).ok_or(ParseError::InvalidValue)?;
    if width_px == 0 || height_px == 0 {
        return Err(ParseError::InvalidValue);
    }
    let meaningful_bits = meaningful_rbsp_bits(&rbsp);
    if height_field_end_bit > meaningful_bits || meaningful_bits <= reader.bit_pos {
        return Err(ParseError::Truncated);
    }

    Ok(ParsedSps {
        nal_header: nal.header(),
        rbsp,
        profile_idc,
        constraint_flags,
        level_idc,
        sps_id,
        chroma_format_idc,
        separate_colour_plane_flag,
        bit_depth_luma_minus8,
        bit_depth_chroma_minus8,
        scaling_matrix_present,
        log2_max_frame_num_minus4,
        pic_order_cnt_type,
        log2_max_pic_order_cnt_lsb_minus4,
        delta_pic_order_always_zero_flag,
        max_num_ref_frames,
        gaps_in_frame_num_value_allowed_flag,
        pic_width_in_mbs,
        pic_height_in_map_units,
        frame_mbs_only_flag,
        direct_8x8_inference_flag,
        crop_left,
        crop_right,
        crop_top,
        crop_bottom,
        vui_parameters_present_flag,
        width_px,
        height_px,
        frame_height_mbs,
        height_field_start_bit,
        height_field_end_bit,
        meaningful_bits,
    })
}

fn parse_pps_nal(nal: NalUnit<'_>) -> Result<ParsedPps, ParseError> {
    if nal.nal_type() != NAL_TYPE_PPS {
        return Err(ParseError::InvalidValue);
    }
    let rbsp = rbsp_from_ebsp(nal.ebsp_payload())?;
    if rbsp.len() < 2 {
        return Err(ParseError::Truncated);
    }
    let mut reader = BitReader::new(&rbsp);
    let pps_id = reader.read_ue()?;
    if pps_id > 255 {
        return Err(ParseError::InvalidValue);
    }
    let sps_id = reader.read_ue()?;
    if sps_id > 31 {
        return Err(ParseError::InvalidValue);
    }
    let entropy_coding_mode_flag = reader.read_bit()? == 1;
    let bottom_field_pic_order_in_frame_present_flag = reader.read_bit()? == 1;
    let num_slice_groups_minus1 = reader.read_ue()?;
    if num_slice_groups_minus1 > 7 {
        return Err(ParseError::InvalidValue);
    }
    if num_slice_groups_minus1 > 0 {
        let slice_group_map_type = reader.read_ue()?;
        if slice_group_map_type > 6 {
            return Err(ParseError::InvalidValue);
        }
        match slice_group_map_type {
            0 => {
                for _ in 0..=num_slice_groups_minus1 {
                    let _run_length_minus1 = reader.read_ue()?;
                }
            }
            2 => {
                for _ in 0..num_slice_groups_minus1 {
                    let _top_left = reader.read_ue()?;
                    let _bottom_right = reader.read_ue()?;
                }
            }
            3 | 4 | 5 => {
                let _slice_group_change_direction_flag = reader.read_bit()?;
                let _slice_group_change_rate_minus1 = reader.read_ue()?;
            }
            6 => {
                let pic_size_in_map_units_minus1 = reader.read_ue()?;
                if pic_size_in_map_units_minus1 > 1_000_000 {
                    return Err(ParseError::InvalidValue);
                }
                let bits_needed = u32::from(num_slice_groups_minus1).saturating_add(1).next_power_of_two().trailing_zeros();
                for _ in 0..=pic_size_in_map_units_minus1 {
                    let _ = reader.read_bits(bits_needed)?;
                }
            }
            _ => {}
        }
    }
    let num_ref_idx_l0_default_active_minus1 = reader.read_ue()?;
    let num_ref_idx_l1_default_active_minus1 = reader.read_ue()?;
    if num_ref_idx_l0_default_active_minus1 > 31 || num_ref_idx_l1_default_active_minus1 > 31 {
        return Err(ParseError::InvalidValue);
    }
    let weighted_pred_flag = reader.read_bit()? == 1;
    let weighted_bipred_idc = reader.read_bits(2)?;
    if weighted_bipred_idc > 2 {
        return Err(ParseError::InvalidValue);
    }
    let _pic_init_qp_minus26 = reader.read_se()?;
    let _pic_init_qs_minus26 = reader.read_se()?;
    let _chroma_qp_index_offset = reader.read_se()?;
    let deblocking_filter_control_present_flag = reader.read_bit()? == 1;
    let constrained_intra_pred_flag = reader.read_bit()? == 1;
    let redundant_pic_cnt_present_flag = reader.read_bit()? == 1;
    if meaningful_rbsp_bits(&rbsp) <= reader.bit_pos {
        return Err(ParseError::Truncated);
    }

    Ok(ParsedPps {
        nal_header: nal.header(),
        rbsp,
        pps_id,
        sps_id,
        entropy_coding_mode_flag,
        bottom_field_pic_order_in_frame_present_flag,
        num_slice_groups_minus1,
        num_ref_idx_l0_default_active_minus1,
        num_ref_idx_l1_default_active_minus1,
        weighted_pred_flag,
        weighted_bipred_idc,
        deblocking_filter_control_present_flag,
        constrained_intra_pred_flag,
        redundant_pic_cnt_present_flag,
    })
}

fn peek_slice_pps_id(rbsp: &[u8]) -> Result<u32, ParseError> {
    let mut reader = BitReader::new(rbsp);
    let _first_mb_in_slice = reader.read_ue()?;
    let _slice_type = reader.read_ue()?;
    let pps_id = reader.read_ue()?;
    if pps_id > 255 {
        return Err(ParseError::InvalidValue);
    }
    Ok(pps_id)
}

fn parse_slice_with_parameter_sets(
    nal: NalUnit<'_>,
    sps: &ParsedSps,
    pps: &ParsedPps,
) -> Result<ParsedSlice, ParseError> {
    let nal_type = nal.nal_type();
    if nal_type != NAL_TYPE_IDR_SLICE && nal_type != NAL_TYPE_NON_IDR_SLICE {
        return Err(ParseError::InvalidValue);
    }
    let rbsp = rbsp_from_ebsp(nal.ebsp_payload())?;
    if rbsp.is_empty() {
        return Err(ParseError::Truncated);
    }
    let meaningful_bits = meaningful_rbsp_bits(&rbsp);
    let mut reader = BitReader::new(&rbsp);

    let first_mb_in_slice = reader.read_ue()?;
    let first_mb_end_bit = reader.bit_pos;
    let slice_type_raw = reader.read_ue()?;
    if slice_type_raw > 9 {
        return Err(ParseError::InvalidValue);
    }
    let slice_type = slice_type_raw % 5;
    let pps_id = reader.read_ue()?;
    if pps_id != pps.pps_id {
        return Err(ParseError::MissingParameterSet);
    }
    let frame_num_start_bit = reader.bit_pos;
    let frame_num_bits = sps.frame_num_bits();
    if !(1..=16).contains(&frame_num_bits) {
        return Err(ParseError::InvalidValue);
    }
    let frame_num = reader.read_bits(frame_num_bits)?;
    let frame_num_end_bit = reader.bit_pos;

    let mut field_pic_flag = false;
    let mut bottom_field_flag = false;
    if !sps.frame_mbs_only_flag {
        field_pic_flag = reader.read_bit()? == 1;
        if field_pic_flag {
            bottom_field_flag = reader.read_bit()? == 1;
        }
    }
    let _ = bottom_field_flag;
    let idr = nal_type == NAL_TYPE_IDR_SLICE;
    let idr_pic_id = if idr {
        let value = reader.read_ue()?;
        if value > 65535 {
            return Err(ParseError::InvalidValue);
        }
        Some(value)
    } else {
        None
    };
    let tail_start_bit = reader.bit_pos;

    let mut pic_order_cnt_lsb = None;
    let mut delta_pic_order_cnt_bottom = None;
    if sps.pic_order_cnt_type == 0 {
        let bits = sps.poc_lsb_bits();
        if !(1..=16).contains(&bits) {
            return Err(ParseError::InvalidValue);
        }
        pic_order_cnt_lsb = Some(reader.read_bits(bits)?);
        if pps.bottom_field_pic_order_in_frame_present_flag && !field_pic_flag {
            delta_pic_order_cnt_bottom = Some(reader.read_se()?);
        }
    } else if sps.pic_order_cnt_type == 1 && !sps.delta_pic_order_always_zero_flag {
        let _delta_pic_order_cnt_0 = reader.read_se()?;
        if pps.bottom_field_pic_order_in_frame_present_flag && !field_pic_flag {
            let _delta_pic_order_cnt_1 = reader.read_se()?;
        }
    }
    if pps.redundant_pic_cnt_present_flag {
        let _redundant_pic_cnt = reader.read_ue()?;
    }
    let is_b = slice_type == 1;
    let is_p = slice_type == 0;
    let is_sp = slice_type == 3;
    let is_si = slice_type == 4;
    let is_i = slice_type == SLICE_TYPE_I;
    if is_b {
        let _direct_spatial_mv_pred_flag = reader.read_bit()?;
    }
    let mut num_ref_idx_l0_active_minus1 = pps.num_ref_idx_l0_default_active_minus1;
    let mut num_ref_idx_l1_active_minus1 = pps.num_ref_idx_l1_default_active_minus1;
    if is_p || is_sp || is_b {
        let override_flag = reader.read_bit()? == 1;
        if override_flag {
            num_ref_idx_l0_active_minus1 = reader.read_ue()?;
            if is_b {
                num_ref_idx_l1_active_minus1 = reader.read_ue()?;
            }
            if num_ref_idx_l0_active_minus1 > 31 || num_ref_idx_l1_active_minus1 > 31 {
                return Err(ParseError::InvalidValue);
            }
        }
    }
    if is_p || is_sp || is_b {
        let modification_flag_l0 = reader.read_bit()? == 1;
        if modification_flag_l0 {
            for _ in 0..MAX_LOOP_ITERATIONS {
                let modification = reader.read_ue()?;
                if modification == 3 {
                    break;
                }
                match modification {
                    0 | 1 | 2 => {
                        let _ = reader.read_ue()?;
                    }
                    _ => return Err(ParseError::InvalidValue),
                }
            }
        }
        if is_b {
            let modification_flag_l1 = reader.read_bit()? == 1;
            if modification_flag_l1 {
                for _ in 0..MAX_LOOP_ITERATIONS {
                    let modification = reader.read_ue()?;
                    if modification == 3 {
                        break;
                    }
                    match modification {
                        0 | 1 | 2 => {
                            let _ = reader.read_ue()?;
                        }
                        _ => return Err(ParseError::InvalidValue),
                    }
                }
            }
        }
    }
    let weighted = (pps.weighted_pred_flag && (is_p || is_sp)) || (pps.weighted_bipred_idc == 1 && is_b);
    let weighted_bipred = pps.weighted_bipred_idc == 2 && is_b;
    if weighted || weighted_bipred {
        let _luma_log2_weight_denom = reader.read_ue()?;
        if sps.chroma_format_idc != 0 {
            let _chroma_log2_weight_denom = reader.read_ue()?;
        }
        let parse_weights = |reader: &mut BitReader<'_>, count_minus1: u32| -> Result<(), ParseError> {
            let count = count_minus1.saturating_add(1).min(32);
            for _ in 0..count {
                let luma_weight_flag = reader.read_bit()? == 1;
                if luma_weight_flag {
                    let _ = reader.read_se()?;
                    let _ = reader.read_se()?;
                }
                if sps.chroma_format_idc != 0 {
                    let chroma_weight_flag = reader.read_bit()? == 1;
                    if chroma_weight_flag {
                        for _ in 0..2 {
                            let _ = reader.read_se()?;
                            let _ = reader.read_se()?;
                        }
                    }
                }
            }
            Ok(())
        };
        parse_weights(&mut reader, num_ref_idx_l0_active_minus1)?;
        if is_b {
            parse_weights(&mut reader, num_ref_idx_l1_active_minus1)?;
        }
    }
    if nal.nal_ref_idc() != 0 {
        if idr {
            let _no_output_of_prior_pics_flag = reader.read_bit()?;
            let _long_term_reference_flag = reader.read_bit()?;
        } else {
            let adaptive_ref_pic_marking_mode_flag = reader.read_bit()? == 1;
            if adaptive_ref_pic_marking_mode_flag {
                for _ in 0..MAX_LOOP_ITERATIONS {
                    let mmco = reader.read_ue()?;
                    if mmco == 0 {
                        break;
                    }
                    match mmco {
                        1 | 2 | 4 | 6 => {
                            let _ = reader.read_ue()?;
                        }
                        3 => {
                            let _ = reader.read_ue()?;
                            let _ = reader.read_ue()?;
                        }
                        5 => {}
                        _ => return Err(ParseError::InvalidValue),
                    }
                }
            }
        }
    }
    if pps.entropy_coding_mode_flag && !is_i && !is_si {
        let _cabac_init_idc = reader.read_ue()?;
    }
    let _slice_qp_delta = reader.read_se()?;
    if is_sp || is_si {
        if is_sp {
            let _sp_for_switch_flag = reader.read_bit()?;
        }
        let _slice_qs_delta = reader.read_se()?;
    }
    let mut disable_deblocking_filter_idc = None;
    let mut deblocking_start_bit = None;
    let mut deblocking_end_bit = None;
    if pps.deblocking_filter_control_present_flag {
        deblocking_start_bit = Some(reader.bit_pos);
        let idc = reader.read_ue()?;
        if idc > 2 {
            return Err(ParseError::InvalidValue);
        }
        disable_deblocking_filter_idc = Some(idc);
        if idc != 1 {
            let _slice_alpha_c0_offset_div2 = reader.read_se()?;
            let _slice_beta_offset_div2 = reader.read_se()?;
        }
        deblocking_end_bit = Some(reader.bit_pos);
    }
    if meaningful_bits <= reader.bit_pos {
        return Err(ParseError::Truncated);
    }

    Ok(ParsedSlice {
        nal_header: nal.header(),
        nal_unit_type: nal_type,
        nal_ref_idc: nal.nal_ref_idc(),
        rbsp,
        first_mb_in_slice,
        slice_type,
        pps_id,
        frame_num,
        idr_pic_id,
        field_pic_flag,
        pic_order_cnt_lsb,
        delta_pic_order_cnt_bottom,
        disable_deblocking_filter_idc,
        deblocking_start_bit,
        deblocking_end_bit,
        first_mb_end_bit,
        frame_num_start_bit,
        frame_num_end_bit,
        tail_start_bit,
        meaningful_bits,
    })
}

// ---------------------------------------------------------------------------
// Diagnostics
// ---------------------------------------------------------------------------

struct Inspection {
    sps: Option<(ParsedSps, Vec<u8>)>,
    pps: Option<(ParsedPps, Vec<u8>)>,
    slice: Option<(ParsedSlice, Vec<u8>)>,
    vcl_count: usize,
    reasons: Vec<SpliceIncompatReason>,
}

fn push_reason(reasons: &mut Vec<SpliceIncompatReason>, reason: SpliceIncompatReason) {
    if !reasons.contains(&reason) && reasons.len() < 32 {
        reasons.push(reason);
    }
}

fn inspect_access_unit(data: &[u8]) -> Inspection {
    let mut inspection = Inspection {
        sps: None,
        pps: None,
        slice: None,
        vcl_count: 0,
        reasons: Vec::new(),
    };
    let nals = match split_annex_b(data) {
        Ok(nals) => nals,
        Err(_) => {
            push_reason(&mut inspection.reasons, SpliceIncompatReason::MalformedNal);
            return inspection;
        }
    };

    let mut sps_units: Vec<(ParsedSps, Vec<u8>)> = Vec::new();
    let mut pps_units: Vec<(ParsedPps, Vec<u8>)> = Vec::new();
    let mut vcl_units: Vec<NalUnit<'_>> = Vec::new();
    for nal in nals {
        match nal.nal_type() {
            NAL_TYPE_SPS => {
                if sps_units.len() < MAX_PARAMETER_SETS {
                    match parse_sps_nal(nal) {
                        Ok(sps) => sps_units.push((sps, nal.bytes.to_vec())),
                        Err(_) => {
                            push_reason(&mut inspection.reasons, SpliceIncompatReason::MalformedNal);
                            return inspection;
                        }
                    }
                }
            }
            NAL_TYPE_PPS => {
                if pps_units.len() < MAX_PARAMETER_SETS {
                    match parse_pps_nal(nal) {
                        Ok(pps) => pps_units.push((pps, nal.bytes.to_vec())),
                        Err(_) => {
                            push_reason(&mut inspection.reasons, SpliceIncompatReason::MalformedNal);
                            return inspection;
                        }
                    }
                }
            }
            NAL_TYPE_IDR_SLICE | NAL_TYPE_NON_IDR_SLICE => {
                inspection.vcl_count = inspection.vcl_count.saturating_add(1);
                if vcl_units.len() < MAX_NAL_UNITS {
                    vcl_units.push(nal);
                }
            }
            _ => {}
        }
    }
    if let Some((sps, raw)) = sps_units.first().cloned() {
        inspection.sps = Some((sps, raw));
    }
    if let Some((pps, raw)) = pps_units.first().cloned() {
        inspection.pps = Some((pps, raw));
    }
    if sps_units.is_empty() || pps_units.is_empty() {
        push_reason(&mut inspection.reasons, SpliceIncompatReason::MissingSpsPps);
        return inspection;
    }
    if vcl_units.is_empty() {
        push_reason(&mut inspection.reasons, SpliceIncompatReason::NoSlices);
        return inspection;
    }
    if inspection.vcl_count > 1 {
        push_reason(&mut inspection.reasons, SpliceIncompatReason::MultipleSlices);
    }

    let Some(first_vcl) = vcl_units.first().copied() else {
        push_reason(&mut inspection.reasons, SpliceIncompatReason::NoSlices);
        return inspection;
    };
    let raw_rbsp = match rbsp_from_ebsp(first_vcl.ebsp_payload()) {
        Ok(rbsp) => rbsp,
        Err(_) => {
            push_reason(&mut inspection.reasons, SpliceIncompatReason::MalformedNal);
            return inspection;
        }
    };
    let pps_id = match peek_slice_pps_id(&raw_rbsp) {
        Ok(id) => id,
        Err(_) => {
            push_reason(&mut inspection.reasons, SpliceIncompatReason::MalformedNal);
            return inspection;
        }
    };
    let Some((pps, _pps_raw)) = pps_units.iter().find(|(pps, _)| pps.pps_id == pps_id).cloned() else {
        push_reason(&mut inspection.reasons, SpliceIncompatReason::MissingSpsPps);
        return inspection;
    };
    let Some((sps, _sps_raw)) = sps_units.iter().find(|(sps, _)| sps.sps_id == pps.sps_id).cloned() else {
        push_reason(&mut inspection.reasons, SpliceIncompatReason::MissingSpsPps);
        return inspection;
    };
    inspection.sps = Some((sps.clone(), sps_units.iter().find(|(unit, _)| unit.sps_id == sps.sps_id).map(|(_, raw)| raw.clone()).unwrap_or_default()));
    inspection.pps = Some((pps.clone(), pps_units.iter().find(|(unit, _)| unit.pps_id == pps.pps_id).map(|(_, raw)| raw.clone()).unwrap_or_default()));

    let slice = match parse_slice_with_parameter_sets(first_vcl, &sps, &pps) {
        Ok(slice) => slice,
        Err(ParseError::MissingParameterSet) => {
            push_reason(&mut inspection.reasons, SpliceIncompatReason::MissingSpsPps);
            return inspection;
        }
        Err(_) => {
            push_reason(&mut inspection.reasons, SpliceIncompatReason::MalformedNal);
            return inspection;
        }
    };

    // Compatibility checks. Order is deterministic; reasons are deduplicated.
    if sps.profile_idc != PROFILE_BASELINE {
        push_reason(&mut inspection.reasons, SpliceIncompatReason::UnsupportedProfile);
    }
    if sps.chroma_format_idc != 1 || sps.separate_colour_plane_flag {
        push_reason(&mut inspection.reasons, SpliceIncompatReason::UnsupportedChroma);
    }
    if sps.bit_depth_luma_minus8 != 0 || sps.bit_depth_chroma_minus8 != 0 {
        push_reason(&mut inspection.reasons, SpliceIncompatReason::UnsupportedBitDepth);
    }
    if sps.scaling_matrix_present {
        push_reason(&mut inspection.reasons, SpliceIncompatReason::UnsupportedSps);
    }
    if !sps.frame_mbs_only_flag {
        push_reason(&mut inspection.reasons, SpliceIncompatReason::InterlacedUnsupported);
    }
    if sps.has_crop() {
        push_reason(&mut inspection.reasons, SpliceIncompatReason::NonZeroCrop);
    }
    if sps.height_px % 16 != 0 {
        push_reason(&mut inspection.reasons, SpliceIncompatReason::HeightNotMbAligned);
    }
    if sps.width_px % 16 != 0 {
        push_reason(&mut inspection.reasons, SpliceIncompatReason::WidthNotMbAligned);
    }
    if pps.entropy_coding_mode_flag {
        push_reason(&mut inspection.reasons, SpliceIncompatReason::CabacUnsupported);
    }
    if pps.num_slice_groups_minus1 != 0 || pps.redundant_pic_cnt_present_flag {
        push_reason(&mut inspection.reasons, SpliceIncompatReason::UnsupportedPps);
    }
    if !pps.deblocking_filter_control_present_flag || slice.disable_deblocking_filter_idc != Some(1) {
        push_reason(&mut inspection.reasons, SpliceIncompatReason::DeblockingNotDisabled);
    }
    if slice.slice_type != SLICE_TYPE_I {
        push_reason(&mut inspection.reasons, SpliceIncompatReason::UnsupportedSliceType);
    }
    if slice.field_pic_flag {
        push_reason(&mut inspection.reasons, SpliceIncompatReason::InterlacedUnsupported);
    }
    if slice.first_mb_in_slice != 0 {
        push_reason(&mut inspection.reasons, SpliceIncompatReason::SliceMismatch);
    }
    inspection.slice = Some((slice, first_vcl.bytes.to_vec()));
    inspection
}

fn recommendation_for(
    sps: Option<&ParsedSps>,
    pps: Option<&ParsedPps>,
    slice: Option<&ParsedSlice>,
    reasons: &[SpliceIncompatReason],
) -> SpliceRecommendation {
    if reasons.is_empty() && sps.is_some() && pps.is_some() && slice.is_some() {
        return SpliceRecommendation::BottomStripSplice;
    }
    let geometry_blockers = [
        SpliceIncompatReason::MissingSpsPps,
        SpliceIncompatReason::MalformedNal,
        SpliceIncompatReason::UnsupportedChroma,
        SpliceIncompatReason::UnsupportedBitDepth,
        SpliceIncompatReason::UnsupportedSps,
        SpliceIncompatReason::UnsupportedPps,
        SpliceIncompatReason::HeightNotMbAligned,
        SpliceIncompatReason::WidthNotMbAligned,
        SpliceIncompatReason::NonZeroCrop,
        SpliceIncompatReason::NoSlices,
        SpliceIncompatReason::InterlacedUnsupported,
        SpliceIncompatReason::SliceMismatch,
        SpliceIncompatReason::ParameterSetMismatch,
        SpliceIncompatReason::ExceedsLevelFrameSize,
    ];
    if sps.is_some() && pps.is_some() && slice.is_some() && !reasons.iter().any(|reason| geometry_blockers.contains(reason)) {
        SpliceRecommendation::ZeroCopyNv12
    } else {
        SpliceRecommendation::PassthroughOnly
    }
}

/// Max frame size (in macroblocks) from ITU-T H.264 Annex A Table A-1.
fn max_frame_size_mbs(level_idc: u8) -> Option<u32> {
    match level_idc {
        9 | 10 => Some(99),
        11 | 12 | 13 => Some(396),
        20 => Some(396),
        21 => Some(792),
        22 => Some(1620),
        30 => Some(1620),
        31 => Some(3600),
        32 => Some(5120),
        40 | 41 => Some(8192),
        42 => Some(8704),
        50 => Some(22080),
        51 | 52 => Some(36864),
        60 | 61 | 62 => Some(139264),
        _ => None,
    }
}

fn max_widget_rows_for(sps: &ParsedSps) -> u32 {
    let Some(max_fs) = max_frame_size_mbs(sps.level_idc) else {
        return 0;
    };
    if sps.pic_width_in_mbs == 0 {
        return 0;
    }
    let max_rows = max_fs / sps.pic_width_in_mbs;
    max_rows.saturating_sub(sps.frame_height_mbs)
}

/// Analyze one Annex-B access unit (SPS, PPS and one or more slices) and return
/// a compact, PII-free compatibility diagnostic. This function never panics on
/// truncated or malformed input.
pub fn analyze_access_unit(data: &[u8]) -> BitstreamSpliceCompat {
    let inspection = inspect_access_unit(data);
    let compatible = inspection.reasons.is_empty()
        && inspection.sps.is_some()
        && inspection.pps.is_some()
        && inspection.slice.is_some();
    let mut reasons = inspection.reasons;
    if !compatible && reasons.is_empty() {
        push_reason(&mut reasons, SpliceIncompatReason::MalformedNal);
    }
    let sps = inspection.sps.as_ref().map(|(sps, _)| sps);
    let pps = inspection.pps.as_ref().map(|(pps, _)| pps);
    let slice = inspection.slice.as_ref().map(|(slice, _)| slice);
    let entropy_coding = pps.map(|pps| {
        if pps.entropy_coding_mode_flag {
            EntropyCoding::Cabac
        } else {
            EntropyCoding::Cavlc
        }
    });
    let deblocking_idc = slice
        .and_then(|slice| slice.disable_deblocking_filter_idc)
        .and_then(|idc| u8::try_from(idc).ok());
    let mode = recommendation_for(sps, pps, slice, &reasons);
    let max_widget_rows_mb = if compatible {
        sps.map(max_widget_rows_for).unwrap_or(0)
    } else {
        0
    };
    BitstreamSpliceCompat {
        compatible,
        reasons,
        profile_idc: sps.map(|sps| sps.profile_idc),
        level_idc: sps.map(|sps| sps.level_idc),
        width_px: sps.map(|sps| sps.width_px),
        height_px: sps.map(|sps| sps.height_px),
        entropy_coding,
        deblocking_idc,
        num_ref_frames: sps.map(|sps| sps.max_num_ref_frames),
        max_widget_rows_mb,
        mode,
    }
}

// ---------------------------------------------------------------------------
// SPS height builder and slice-header rewriting
// ---------------------------------------------------------------------------

fn rebuild_sps_rbsp(sps: &ParsedSps, new_pic_height_in_map_units: u32) -> Result<Vec<u8>, ParseError> {
    if new_pic_height_in_map_units == 0 || new_pic_height_in_map_units > MAX_FRAME_MBS_DIMENSION {
        return Err(ParseError::InvalidValue);
    }
    let new_height_minus1 = new_pic_height_in_map_units.checked_sub(1).ok_or(ParseError::InvalidValue)?;
    if sps.height_field_start_bit > sps.height_field_end_bit || sps.height_field_end_bit > sps.meaningful_bits {
        return Err(ParseError::InvalidValue);
    }
    let mut writer = BitWriter::new();
    writer.copy_bits_from(&sps.rbsp, 0, sps.height_field_start_bit)?;
    writer.write_ue(new_height_minus1)?;
    writer.copy_bits_from(&sps.rbsp, sps.height_field_end_bit, sps.meaningful_bits)?;
    writer.align_zero()?;
    Ok(writer.into_bytes())
}

/// Separate SPS builder: replace `pic_height_in_map_units_minus1` so the
/// combined SPS has `new_pic_height_in_map_units` macroblock rows, keeping all
/// other SPS syntax (including VUI) intact. Input and output are raw NAL bytes
/// (NAL header plus EBSP payload, without Annex-B start code). Experimental and
/// offline-only.
pub fn build_sps_with_height(
    sps_ebsp_nal: &[u8],
    new_pic_height_in_map_units: u32,
) -> Result<Vec<u8>, SpliceIncompatReason> {
    let Some(&header) = sps_ebsp_nal.first() else {
        return Err(SpliceIncompatReason::MalformedNal);
    };
    if header & 0x80 != 0 || header & 0x1f != NAL_TYPE_SPS {
        return Err(SpliceIncompatReason::MalformedNal);
    }
    let nal = NalUnit { bytes: sps_ebsp_nal };
    let sps = parse_sps_nal(nal).map_err(|_| SpliceIncompatReason::MalformedNal)?;
    let rbsp = rebuild_sps_rbsp(&sps, new_pic_height_in_map_units).map_err(|_| SpliceIncompatReason::MalformedNal)?;
    let payload = ebsp_from_rbsp(&rbsp).map_err(|_| SpliceIncompatReason::MalformedNal)?;
    let mut out = Vec::with_capacity(payload.len().saturating_add(1));
    out.push(sps.nal_header);
    out.extend_from_slice(&payload);
    Ok(out)
}

fn rewrite_widget_slice_nal(
    slice: &ParsedSlice,
    sps: &ParsedSps,
    new_first_mb: u32,
    new_frame_num: u32,
    new_idr_pic_id: Option<u32>,
) -> Result<Vec<u8>, ParseError> {
    let frame_num_bits = sps.frame_num_bits();
    if !(1..=16).contains(&frame_num_bits) {
        return Err(ParseError::InvalidValue);
    }
    if new_frame_num >= (1u32 << frame_num_bits) {
        return Err(ParseError::InvalidValue);
    }
    if slice.frame_num_start_bit < slice.first_mb_end_bit || slice.frame_num_end_bit > slice.tail_start_bit {
        return Err(ParseError::InvalidValue);
    }
    if slice.tail_start_bit > slice.meaningful_bits || slice.meaningful_bits > slice.rbsp.len().saturating_mul(8) {
        return Err(ParseError::InvalidValue);
    }
    let mut writer = BitWriter::new();
    writer.write_ue(new_first_mb)?;
    // Preserve slice_type and pic_parameter_set_id exactly as encoded.
    writer.copy_bits_from(&slice.rbsp, slice.first_mb_end_bit, slice.frame_num_start_bit)?;
    writer.write_bits(new_frame_num, frame_num_bits)?;
    if slice.nal_unit_type == NAL_TYPE_IDR_SLICE {
        let idr_pic_id = new_idr_pic_id.ok_or(ParseError::InvalidValue)?;
        writer.write_ue(idr_pic_id)?;
    }
    writer.copy_bits_from(&slice.rbsp, slice.tail_start_bit, slice.meaningful_bits)?;
    writer.align_zero()?;
    let rbsp = writer.into_bytes();
    let payload = ebsp_from_rbsp(&rbsp)?;
    let mut out = Vec::with_capacity(payload.len().saturating_add(1));
    out.push(slice.nal_header);
    out.extend_from_slice(&payload);
    Ok(out)
}

fn append_annex_b_nal(out: &mut Vec<u8>, nal: &[u8]) {
    out.extend_from_slice(&[0, 0, 0, 1]);
    out.extend_from_slice(nal);
}

fn slices_match_for_splice(top: &ParsedSlice, widget: &ParsedSlice) -> bool {
    if top.nal_unit_type != widget.nal_unit_type || top.nal_ref_idc != widget.nal_ref_idc {
        return false;
    }
    if top.nal_unit_type == NAL_TYPE_NON_IDR_SLICE && top.idr_pic_id.is_some() {
        return false;
    }
    if top.pic_order_cnt_lsb != widget.pic_order_cnt_lsb {
        return false;
    }
    if top.delta_pic_order_cnt_bottom != widget.delta_pic_order_cnt_bottom {
        return false;
    }
    true
}

/// Prototype bottom-strip slice concatenation.
///
/// `top_access_unit` is the iPhone/top CarPlay Annex-B access unit containing
/// SPS, PPS and a single compatible I slice at the top height. `widget_access_unit`
/// is a pre-encoded Annex-B access unit (SPS, PPS and a single compatible I
/// slice, encoded at the same width and with identical codec settings) for the
/// bottom widget strip. Both inputs are validated strictly first; on any
/// mismatch this returns `Err(reasons)` and writes nothing.
///
/// Output order is combined SPS, top PPS, untouched top slice, rewritten widget
/// slice. The top slice NAL bytes are never modified. Only the widget slice
/// header's `first_mb_in_slice`, `frame_num` (and `idr_pic_id` when IDR) are
/// rewritten, with emulation prevention bytes regenerated.
pub fn splice_bottom_strip(top_access_unit: &[u8], widget_access_unit: &[u8]) -> Result<SplicedBottomStrip, Vec<SpliceIncompatReason>> {
    let top = inspect_access_unit(top_access_unit);
    let widget = inspect_access_unit(widget_access_unit);
    let mut reasons = Vec::new();
    for reason in top.reasons.iter().chain(widget.reasons.iter()) {
        push_reason(&mut reasons, *reason);
    }

    let top_sps = top.sps.as_ref().map(|(sps, _)| sps);
    let top_pps = top.pps.as_ref().map(|(pps, _)| pps);
    let top_slice_entry = top.slice.as_ref();
    let widget_sps = widget.sps.as_ref().map(|(sps, _)| sps);
    let widget_pps = widget.pps.as_ref().map(|(pps, _)| pps);
    let widget_slice_entry = widget.slice.as_ref();

    let (Some(top_sps), Some(top_pps), Some((top_slice, top_slice_raw))) = (top_sps, top_pps, top_slice_entry) else {
        if reasons.is_empty() {
            push_reason(&mut reasons, SpliceIncompatReason::MissingSpsPps);
        }
        return Err(reasons);
    };
    let (Some(widget_sps), Some(widget_pps), Some((widget_slice, _))) = (widget_sps, widget_pps, widget_slice_entry) else {
        if reasons.is_empty() {
            push_reason(&mut reasons, SpliceIncompatReason::MissingSpsPps);
        }
        return Err(reasons);
    };
    if !reasons.is_empty() {
        return Err(reasons);
    }

    if !top_sps.same_parameters_except_height(widget_sps) || !top_pps.same_parameters(widget_pps) {
        push_reason(&mut reasons, SpliceIncompatReason::ParameterSetMismatch);
    }
    if top_slice.pps_id != widget_slice.pps_id {
        push_reason(&mut reasons, SpliceIncompatReason::ParameterSetMismatch);
    }
    if !slices_match_for_splice(top_slice, widget_slice) {
        push_reason(&mut reasons, SpliceIncompatReason::SliceMismatch);
    }
    if widget_slice.first_mb_in_slice != 0 || top_slice.first_mb_in_slice != 0 {
        push_reason(&mut reasons, SpliceIncompatReason::SliceMismatch);
    }
    if top_slice.nal_unit_type == NAL_TYPE_IDR_SLICE && (top_slice.idr_pic_id.is_none() || widget_slice.idr_pic_id.is_none()) {
        push_reason(&mut reasons, SpliceIncompatReason::SliceMismatch);
    }
    if !top_sps.frame_mbs_only_flag || !widget_sps.frame_mbs_only_flag {
        push_reason(&mut reasons, SpliceIncompatReason::InterlacedUnsupported);
    }

    let top_height_mbs = top_sps.pic_height_in_map_units;
    let Some(total_height_mbs) = top_height_mbs.checked_add(widget_sps.pic_height_in_map_units) else {
        push_reason(&mut reasons, SpliceIncompatReason::ExceedsLevelFrameSize);
        return Err(reasons);
    };
    if total_height_mbs > MAX_FRAME_MBS_DIMENSION {
        push_reason(&mut reasons, SpliceIncompatReason::ExceedsLevelFrameSize);
    }
    let Some(total_mbs) = top_sps.pic_width_in_mbs.checked_mul(total_height_mbs) else {
        push_reason(&mut reasons, SpliceIncompatReason::ExceedsLevelFrameSize);
        return Err(reasons);
    };
    // An unknown level has no known limit, so it is rejected as well.
    if !max_frame_size_mbs(top_sps.level_idc).is_some_and(|max_fs| total_mbs <= max_fs) {
        push_reason(&mut reasons, SpliceIncompatReason::ExceedsLevelFrameSize);
    }
    let Some(widget_first_mb) = top_sps.pic_width_in_mbs.checked_mul(top_height_mbs) else {
        push_reason(&mut reasons, SpliceIncompatReason::ExceedsLevelFrameSize);
        return Err(reasons);
    };
    if !reasons.is_empty() {
        return Err(reasons);
    }

    let combined_sps_rbsp = match rebuild_sps_rbsp(top_sps, total_height_mbs) {
        Ok(rbsp) => rbsp,
        Err(_) => {
            push_reason(&mut reasons, SpliceIncompatReason::MalformedNal);
            return Err(reasons);
        }
    };
    let combined_sps_payload = match ebsp_from_rbsp(&combined_sps_rbsp) {
        Ok(payload) => payload,
        Err(_) => {
            push_reason(&mut reasons, SpliceIncompatReason::MalformedNal);
            return Err(reasons);
        }
    };
    let mut combined_sps_nal = Vec::with_capacity(combined_sps_payload.len().saturating_add(1));
    combined_sps_nal.push(top_sps.nal_header);
    combined_sps_nal.extend_from_slice(&combined_sps_payload);

    let Some((_, top_pps_raw)) = top.pps.as_ref() else {
        push_reason(&mut reasons, SpliceIncompatReason::MissingSpsPps);
        return Err(reasons);
    };
    let rewritten_widget = match rewrite_widget_slice_nal(
        widget_slice,
        top_sps,
        widget_first_mb,
        top_slice.frame_num,
        top_slice.idr_pic_id,
    ) {
        Ok(nal) => nal,
        Err(_) => {
            push_reason(&mut reasons, SpliceIncompatReason::MalformedNal);
            return Err(reasons);
        }
    };

    let mut annex_b = Vec::new();
    append_annex_b_nal(&mut annex_b, &combined_sps_nal);
    append_annex_b_nal(&mut annex_b, top_pps_raw);
    append_annex_b_nal(&mut annex_b, top_slice_raw);
    append_annex_b_nal(&mut annex_b, &rewritten_widget);

    let combined_height_px = total_height_mbs.checked_mul(16).unwrap_or(0);
    Ok(SplicedBottomStrip {
        annex_b,
        width_px: top_sps.width_px,
        height_px: combined_height_px,
        top_height_px: top_sps.height_px,
        strip_height_px: widget_sps.height_px,
        widget_first_mb,
        frame_num: top_slice.frame_num,
        idr_pic_id: top_slice.idr_pic_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy)]
    struct SyntheticSps {
        width_mbs: u32,
        height_mbs: u32,
        level_idc: u8,
        num_ref_frames: u32,
        crop: Option<[u32; 4]>,
        profile_idc: u8,
        frame_mbs_only: bool,
    }

    impl SyntheticSps {
        fn simple(width_mbs: u32, height_mbs: u32) -> Self {
            Self {
                width_mbs,
                height_mbs,
                level_idc: 31,
                num_ref_frames: 2,
                crop: None,
                profile_idc: PROFILE_BASELINE,
                frame_mbs_only: true,
            }
        }
    }

    #[derive(Clone, Copy)]
    struct SyntheticPps {
        cabac: bool,
        deblocking_control: bool,
    }

    impl Default for SyntheticPps {
        fn default() -> Self {
            Self { cabac: false, deblocking_control: true }
        }
    }

    #[derive(Clone, Copy)]
    struct SyntheticSlice {
        nal_header: u8,
        first_mb: u32,
        slice_type: u32,
        frame_num: u32,
        idr_pic_id: u32,
        poc_lsb: u32,
        deblocking_idc: Option<u32>,
        aligned_tail: bool,
    }

    impl Default for SyntheticSlice {
        fn default() -> Self {
            Self {
                nal_header: 0x65,
                first_mb: 0,
                slice_type: SLICE_TYPE_I,
                frame_num: 0,
                idr_pic_id: 0,
                poc_lsb: 0,
                deblocking_idc: Some(1),
                aligned_tail: false,
            }
        }
    }

    fn finish_rbsp(writer: &mut BitWriter) {
        writer.write_bit(true).unwrap();
        writer.align_zero().unwrap();
    }

    fn make_nal(header: u8, rbsp: &[u8]) -> Vec<u8> {
        let mut nal = vec![header];
        nal.extend_from_slice(&ebsp_from_rbsp(rbsp).unwrap());
        nal
    }

    fn annex_b(nals: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        for nal in nals {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
        }
        out
    }

    fn synthetic_sps(spec: SyntheticSps) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.write_bits(u32::from(spec.profile_idc), 8).unwrap();
        w.write_bits(0x40, 8).unwrap(); // constrained_set1_flag
        w.write_bits(u32::from(spec.level_idc), 8).unwrap();
        w.write_ue(0).unwrap(); // seq_parameter_set_id
        w.write_ue(0).unwrap(); // log2_max_frame_num_minus4 => 4 bits
        w.write_ue(0).unwrap(); // pic_order_cnt_type = 0
        w.write_ue(0).unwrap(); // log2_max_pic_order_cnt_lsb_minus4 => 4 bits
        w.write_ue(spec.num_ref_frames).unwrap();
        w.write_bit(false).unwrap(); // gaps_in_frame_num_value_allowed_flag
        w.write_ue(spec.width_mbs - 1).unwrap();
        w.write_ue(spec.height_mbs - 1).unwrap();
        w.write_bit(spec.frame_mbs_only).unwrap();
        if !spec.frame_mbs_only {
            w.write_bit(false).unwrap(); // mb_adaptive_frame_field_flag
        }
        w.write_bit(true).unwrap(); // direct_8x8_inference_flag
        let has_crop = spec.crop.is_some();
        w.write_bit(has_crop).unwrap();
        if let Some([left, right, top, bottom]) = spec.crop {
            w.write_ue(left).unwrap();
            w.write_ue(right).unwrap();
            w.write_ue(top).unwrap();
            w.write_ue(bottom).unwrap();
        }
        w.write_bit(false).unwrap(); // vui_parameters_present_flag
        finish_rbsp(&mut w);
        make_nal(0x67, &w.into_bytes())
    }

    fn synthetic_pps(spec: SyntheticPps) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.write_ue(0).unwrap(); // pic_parameter_set_id
        w.write_ue(0).unwrap(); // seq_parameter_set_id
        w.write_bit(spec.cabac).unwrap();
        w.write_bit(false).unwrap(); // bottom_field_pic_order_in_frame_present_flag
        w.write_ue(0).unwrap(); // num_slice_groups_minus1
        w.write_ue(0).unwrap(); // num_ref_idx_l0_default_active_minus1
        w.write_ue(0).unwrap(); // num_ref_idx_l1_default_active_minus1
        w.write_bit(false).unwrap(); // weighted_pred_flag
        w.write_bits(0, 2).unwrap(); // weighted_bipred_idc
        w.write_ue(0).unwrap(); // pic_init_qp_minus26 (se 0)
        w.write_ue(0).unwrap(); // pic_init_qs_minus26 (se 0)
        w.write_ue(0).unwrap(); // chroma_qp_index_offset (se 0)
        w.write_bit(spec.deblocking_control).unwrap();
        w.write_bit(false).unwrap(); // constrained_intra_pred_flag
        w.write_bit(false).unwrap(); // redundant_pic_cnt_present_flag
        finish_rbsp(&mut w);
        make_nal(0x68, &w.into_bytes())
    }

    fn synthetic_slice_nal(spec: SyntheticSlice) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.write_ue(spec.first_mb).unwrap();
        w.write_ue(spec.slice_type).unwrap();
        w.write_ue(0).unwrap(); // pic_parameter_set_id
        w.write_bits(spec.frame_num, 4).unwrap();
        let nal_type = spec.nal_header & 0x1f;
        if nal_type == NAL_TYPE_IDR_SLICE {
            w.write_ue(spec.idr_pic_id).unwrap();
        }
        w.write_bits(spec.poc_lsb, 4).unwrap();
        if nal_type == NAL_TYPE_IDR_SLICE {
            w.write_bit(false).unwrap(); // no_output_of_prior_pics_flag
            w.write_bit(false).unwrap(); // long_term_reference_flag
        } else {
            w.write_bit(false).unwrap(); // adaptive_ref_pic_marking_mode_flag
        }
        w.write_ue(0).unwrap(); // slice_qp_delta (se 0)
        if let Some(idc) = spec.deblocking_idc {
            w.write_ue(idc).unwrap();
            if idc != 1 {
                w.write_ue(0).unwrap(); // slice_alpha_c0_offset_div2 (se 0)
                w.write_ue(0).unwrap(); // slice_beta_offset_div2 (se 0)
            }
        }
        if spec.aligned_tail {
            while w.bit_len % 8 != 0 {
                w.write_bit(false).unwrap();
            }
            // Slice payload containing 00 00 01, forcing an emulation-prevention byte.
            w.write_bits(0x00, 8).unwrap();
            w.write_bits(0x00, 8).unwrap();
            w.write_bits(0x01, 8).unwrap();
        }
        finish_rbsp(&mut w);
        make_nal(spec.nal_header, &w.into_bytes())
    }

    fn synthetic_access_unit(
        width_mbs: u32,
        height_mbs: u32,
        pps: SyntheticPps,
        slice: SyntheticSlice,
    ) -> Vec<u8> {
        annex_b(&[
            synthetic_sps(SyntheticSps::simple(width_mbs, height_mbs)),
            synthetic_pps(pps),
            synthetic_slice_nal(slice),
        ])
    }

    #[test]
    fn parses_valid_cavlc_baseline_sps_pps_and_slice() {
        let unit = synthetic_access_unit(20, 20, SyntheticPps::default(), SyntheticSlice::default());
        let diagnostic = analyze_access_unit(&unit);
        assert!(diagnostic.compatible, "reasons: {:?}", diagnostic.reasons);
        assert!(diagnostic.reasons.is_empty());
        assert_eq!(diagnostic.profile_idc, Some(PROFILE_BASELINE));
        assert_eq!(diagnostic.level_idc, Some(31));
        assert_eq!(diagnostic.width_px, Some(320));
        assert_eq!(diagnostic.height_px, Some(320));
        assert_eq!(diagnostic.entropy_coding, Some(EntropyCoding::Cavlc));
        assert_eq!(diagnostic.deblocking_idc, Some(1));
        assert_eq!(diagnostic.num_ref_frames, Some(2));
        assert_eq!(diagnostic.mode, SpliceRecommendation::BottomStripSplice);
        assert_eq!(diagnostic.max_widget_rows_mb, 3600 / 20 - 20);
    }

    #[test]
    fn rejects_cabac_deblocking_cropped_and_multi_slice_streams() {
        let cabac = synthetic_access_unit(
            20,
            20,
            SyntheticPps { cabac: true, deblocking_control: true },
            SyntheticSlice::default(),
        );
        let diagnostic = analyze_access_unit(&cabac);
        assert!(!diagnostic.compatible);
        assert!(diagnostic.reasons.contains(&SpliceIncompatReason::CabacUnsupported));
        assert_eq!(diagnostic.mode, SpliceRecommendation::ZeroCopyNv12);

        let deblocking = synthetic_access_unit(
            20,
            20,
            SyntheticPps::default(),
            SyntheticSlice { deblocking_idc: Some(0), ..SyntheticSlice::default() },
        );
        let diagnostic = analyze_access_unit(&deblocking);
        assert!(!diagnostic.compatible);
        assert!(diagnostic.reasons.contains(&SpliceIncompatReason::DeblockingNotDisabled));
        assert_eq!(diagnostic.deblocking_idc, Some(0));

        let no_deblocking_signal = synthetic_access_unit(
            20,
            20,
            SyntheticPps { cabac: false, deblocking_control: false },
            SyntheticSlice { deblocking_idc: None, ..SyntheticSlice::default() },
        );
        let diagnostic = analyze_access_unit(&no_deblocking_signal);
        assert!(!diagnostic.compatible);
        assert!(diagnostic.reasons.contains(&SpliceIncompatReason::DeblockingNotDisabled));
        assert_eq!(diagnostic.deblocking_idc, None);

        let cropped_sps = synthetic_sps(SyntheticSps { crop: Some([0, 1, 0, 1]), ..SyntheticSps::simple(20, 20) });
        let cropped = annex_b(&[
            cropped_sps,
            synthetic_pps(SyntheticPps::default()),
            synthetic_slice_nal(SyntheticSlice::default()),
        ]);
        let diagnostic = analyze_access_unit(&cropped);
        assert!(!diagnostic.compatible);
        assert!(diagnostic.reasons.contains(&SpliceIncompatReason::NonZeroCrop));
        assert!(diagnostic.reasons.contains(&SpliceIncompatReason::HeightNotMbAligned));
        assert!(diagnostic.reasons.contains(&SpliceIncompatReason::WidthNotMbAligned));
        assert_eq!(diagnostic.mode, SpliceRecommendation::PassthroughOnly);

        let multi = annex_b(&[
            synthetic_sps(SyntheticSps::simple(20, 20)),
            synthetic_pps(SyntheticPps::default()),
            synthetic_slice_nal(SyntheticSlice::default()),
            synthetic_slice_nal(SyntheticSlice { first_mb: 100, ..SyntheticSlice::default() }),
        ]);
        let diagnostic = analyze_access_unit(&multi);
        assert!(!diagnostic.compatible);
        assert!(diagnostic.reasons.contains(&SpliceIncompatReason::MultipleSlices));
    }

    #[test]
    fn rejects_unsupported_profile_chroma_and_slice_type() {
        let high = annex_b(&[
            {
                let mut w = BitWriter::new();
                w.write_bits(100, 8).unwrap(); // High
                w.write_bits(0, 8).unwrap();
                w.write_bits(31, 8).unwrap();
                w.write_ue(0).unwrap(); // sps id
                w.write_ue(1).unwrap(); // chroma 4:2:0
                w.write_ue(0).unwrap(); // luma depth
                w.write_ue(0).unwrap(); // chroma depth
                w.write_bit(false).unwrap(); // qpprime
                w.write_bit(false).unwrap(); // scaling
                w.write_ue(0).unwrap(); // log2 frame num
                w.write_ue(0).unwrap(); // poc type
                w.write_ue(0).unwrap(); // log2 poc
                w.write_ue(1).unwrap(); // refs
                w.write_bit(false).unwrap(); // gaps
                w.write_ue(19).unwrap(); // width 20
                w.write_ue(19).unwrap(); // height 20
                w.write_bit(true).unwrap(); // frame_mbs_only
                w.write_bit(true).unwrap(); // direct8x8
                w.write_bit(false).unwrap(); // crop
                w.write_bit(false).unwrap(); // vui
                finish_rbsp(&mut w);
                make_nal(0x67, &w.into_bytes())
            },
            synthetic_pps(SyntheticPps::default()),
            synthetic_slice_nal(SyntheticSlice::default()),
        ]);
        let diagnostic = analyze_access_unit(&high);
        assert!(!diagnostic.compatible);
        assert!(diagnostic.reasons.contains(&SpliceIncompatReason::UnsupportedProfile));

        let b_slice = synthetic_access_unit(
            20,
            20,
            SyntheticPps::default(),
            SyntheticSlice { slice_type: 1, ..SyntheticSlice::default() },
        );
        // B slice syntax needs more header fields; parsing may reject or report type.
        let diagnostic = analyze_access_unit(&b_slice);
        assert!(!diagnostic.compatible);
    }

    #[test]
    fn emulation_prevention_restarts_the_zero_run_after_0x03() {
        for (rbsp, ebsp) in [
            (&[0u8, 0, 0, 0, 0x80][..], &[0u8, 0, 3, 0, 0, 0x80][..]),
            (&[0, 0, 0, 1], &[0, 0, 3, 0, 1]),
            (&[0, 0, 0, 3], &[0, 0, 3, 0, 3]),
        ] {
            assert_eq!(ebsp_from_rbsp(rbsp).unwrap(), ebsp);
            assert_eq!(rbsp_from_ebsp(ebsp).unwrap(), rbsp);
        }
    }

    #[test]
    fn rejects_level_overflow_and_unknown_level() {
        // 20x20 + 20x4 = 480 MBs: over level 1.0 (99) and 2.0 (396).
        for level_idc in [10, 20, 99] {
            let unit = |height_mbs| {
                annex_b(&[
                    synthetic_sps(SyntheticSps { level_idc, ..SyntheticSps::simple(20, height_mbs) }),
                    synthetic_pps(SyntheticPps::default()),
                    synthetic_slice_nal(SyntheticSlice::default()),
                ])
            };
            let reasons = splice_bottom_strip(&unit(20), &unit(4)).unwrap_err();
            assert_eq!(reasons, vec![SpliceIncompatReason::ExceedsLevelFrameSize], "level {level_idc}");
        }
    }

    #[test]
    fn parses_mmco_operand_counts_before_deblocking_idc() {
        // (operation, number of ue(v) operands)
        for (mmco, operands) in [(3, 2), (5, 0)] {
            let mut w = BitWriter::new();
            w.write_ue(0).unwrap(); // first_mb_in_slice
            w.write_ue(SLICE_TYPE_I).unwrap();
            w.write_ue(0).unwrap(); // pic_parameter_set_id
            w.write_bits(0, 4).unwrap(); // frame_num
            w.write_bits(0, 4).unwrap(); // pic_order_cnt_lsb
            w.write_bit(true).unwrap(); // adaptive_ref_pic_marking_mode_flag
            w.write_ue(mmco).unwrap();
            for _ in 0..operands {
                w.write_ue(0).unwrap();
            }
            w.write_ue(0).unwrap(); // end of operations
            w.write_ue(0).unwrap(); // slice_qp_delta
            w.write_ue(1).unwrap(); // disable_deblocking_filter_idc
            finish_rbsp(&mut w);
            let unit = annex_b(&[
                synthetic_sps(SyntheticSps::simple(20, 20)),
                synthetic_pps(SyntheticPps::default()),
                make_nal(0x41, &w.into_bytes()),
            ]);
            let diagnostic = analyze_access_unit(&unit);
            assert!(diagnostic.compatible, "mmco {mmco}: {:?}", diagnostic.reasons);
            assert_eq!(diagnostic.deblocking_idc, Some(1));
        }
    }

    #[test]
    fn rejects_truncated_and_malformed_nals_without_panicking() {
        let valid = synthetic_access_unit(20, 20, SyntheticPps::default(), SyntheticSlice::default());
        for cut in [0, 1, 3, 4, 8, valid.len() / 3, valid.len() / 2, valid.len() - 1] {
            let diagnostic = analyze_access_unit(&valid[..cut.min(valid.len())]);
            assert!(!diagnostic.compatible, "cut {cut} should be rejected");
            assert_eq!(diagnostic.mode, SpliceRecommendation::PassthroughOnly);
        }
        assert!(analyze_access_unit(&[0, 0, 0, 1]).reasons.contains(&SpliceIncompatReason::MalformedNal));
        assert!(analyze_access_unit(&[1, 2, 3, 4, 5]).reasons.contains(&SpliceIncompatReason::MalformedNal));
        let malformed_slice = annex_b(&[
            synthetic_sps(SyntheticSps::simple(20, 20)),
            synthetic_pps(SyntheticPps::default()),
            vec![0x65, 0xff, 0xff, 0xff],
        ]);
        let diagnostic = analyze_access_unit(&malformed_slice);
        assert!(!diagnostic.compatible);
        assert!(diagnostic.reasons.contains(&SpliceIncompatReason::MalformedNal));

        // Missing PPS leaves a readable SPS in the diagnostic but still rejects.
        let missing_pps = annex_b(&[
            synthetic_sps(SyntheticSps::simple(20, 20)),
            synthetic_slice_nal(SyntheticSlice::default()),
        ]);
        let diagnostic = analyze_access_unit(&missing_pps);
        assert!(!diagnostic.compatible);
        assert!(diagnostic.reasons.contains(&SpliceIncompatReason::MissingSpsPps));
        assert_eq!(diagnostic.profile_idc, Some(PROFILE_BASELINE));
    }

    #[test]
    fn emulation_prevention_bytes_round_trip() {
        let rbsp = [
            0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x02, 0x00, 0x00, 0x03, 0x01, 0x80,
        ];
        let ebsp = ebsp_from_rbsp(&rbsp).unwrap();
        assert_eq!(rbsp_from_ebsp(&ebsp).unwrap(), rbsp);
        for window in ebsp.windows(3) {
            assert!(!(window == [0x00, 0x00, 0x01] || window == [0x00, 0x00, 0x02]));
        }
        let zeros_then_one = ebsp_from_rbsp(&[0, 0, 0, 0, 1]).unwrap();
        assert_eq!(zeros_then_one, vec![0, 0, 3, 0, 0, 3, 1]);
        assert_eq!(rbsp_from_ebsp(&zeros_then_one).unwrap(), vec![0, 0, 0, 0, 1]);
    }

    #[test]
    fn sps_height_builder_recomputes_map_units_and_round_trips_ebsp() {
        let sps = synthetic_sps(SyntheticSps::simple(20, 20));
        let rebuilt = build_sps_with_height(&sps, 24).unwrap();
        let nal = NalUnit { bytes: &rebuilt };
        let parsed = parse_sps_nal(nal).unwrap();
        assert_eq!(parsed.pic_height_in_map_units, 24);
        assert_eq!(parsed.height_px, 384);
        assert_eq!(parsed.width_px, 320);
        assert_eq!(parsed.profile_idc, PROFILE_BASELINE);
        assert_eq!(build_sps_with_height(&sps, 0), Err(SpliceIncompatReason::MalformedNal));
        assert_eq!(build_sps_with_height(&rebuilt[..1], 24), Err(SpliceIncompatReason::MalformedNal));
    }

    #[test]
    fn bottom_strip_splice_concatenates_annex_b_and_rewrites_widget_slice() {
        let top_slice_spec = SyntheticSlice { frame_num: 3, idr_pic_id: 5, poc_lsb: 0, ..SyntheticSlice::default() };
        let top_slice_nal = synthetic_slice_nal(top_slice_spec);
        let top = annex_b(&[
            synthetic_sps(SyntheticSps::simple(20, 20)),
            synthetic_pps(SyntheticPps::default()),
            top_slice_nal.clone(),
        ]);
        let widget_slice_spec = SyntheticSlice {
            frame_num: 0,
            idr_pic_id: 0,
            poc_lsb: 0,
            aligned_tail: true,
            ..SyntheticSlice::default()
        };
        let widget = annex_b(&[
            synthetic_sps(SyntheticSps::simple(20, 4)),
            synthetic_pps(SyntheticPps::default()),
            synthetic_slice_nal(widget_slice_spec),
        ]);

        let spliced = splice_bottom_strip(&top, &widget).unwrap();
        assert_eq!(spliced.width_px, 320);
        assert_eq!(spliced.top_height_px, 320);
        assert_eq!(spliced.strip_height_px, 64);
        assert_eq!(spliced.height_px, 384);
        assert_eq!(spliced.widget_first_mb, 20 * 20);
        assert_eq!(spliced.frame_num, 3);
        assert_eq!(spliced.idr_pic_id, Some(5));

        let nals = split_annex_b(&spliced.annex_b).unwrap();
        assert_eq!(nals.len(), 4);
        assert_eq!(nals.iter().map(|nal| nal.nal_type()).collect::<Vec<_>>(), vec![7, 8, 5, 5]);

        let combined_sps = parse_sps_nal(nals[0]).unwrap();
        let combined_pps = parse_pps_nal(nals[1]).unwrap();
        assert_eq!(combined_sps.pic_height_in_map_units, 24);
        assert_eq!(combined_sps.height_px, 384);
        // The top / iPhone slice is copied untouched, byte for byte.
        assert_eq!(nals[2].bytes, top_slice_nal.as_slice());

        let widget_slice = parse_slice_with_parameter_sets(nals[3], &combined_sps, &combined_pps).unwrap();
        assert_eq!(widget_slice.first_mb_in_slice, 400);
        assert_eq!(widget_slice.frame_num, 3);
        assert_eq!(widget_slice.idr_pic_id, Some(5));
        assert_eq!(widget_slice.nal_unit_type, NAL_TYPE_IDR_SLICE);
        assert!(widget_slice.slice_type == SLICE_TYPE_I);
        // Emulation prevention is regenerated for rewritten EBSP and no extra
        // Annex-B start code was introduced inside the NAL.
        assert_eq!(rbsp_from_ebsp(nals[3].ebsp_payload()).unwrap(), widget_slice.rbsp);
        let mut wire = vec![0, 0, 0, 1];
        wire.extend_from_slice(nals[3].bytes);
        assert_eq!(split_annex_b(&wire).unwrap().len(), 1);
    }

    #[test]
    fn bottom_strip_splice_rejects_mismatches_and_malformed_inputs() {
        let top = synthetic_access_unit(20, 20, SyntheticPps::default(), SyntheticSlice::default());
        let wrong_width = synthetic_access_unit(16, 4, SyntheticPps::default(), SyntheticSlice::default());
        let err = splice_bottom_strip(&top, &wrong_width).unwrap_err();
        assert!(err.contains(&SpliceIncompatReason::ParameterSetMismatch));

        let cabac_widget = synthetic_access_unit(
            20,
            4,
            SyntheticPps { cabac: true, deblocking_control: true },
            SyntheticSlice::default(),
        );
        let err = splice_bottom_strip(&top, &cabac_widget).unwrap_err();
        assert!(err.contains(&SpliceIncompatReason::CabacUnsupported));

        let cropped_widget_nal = annex_b(&[
            synthetic_sps(SyntheticSps { crop: Some([0, 1, 0, 0]), ..SyntheticSps::simple(20, 4) }),
            synthetic_pps(SyntheticPps::default()),
            synthetic_slice_nal(SyntheticSlice::default()),
        ]);
        let err = splice_bottom_strip(&top, &cropped_widget_nal).unwrap_err();
        assert!(err.contains(&SpliceIncompatReason::NonZeroCrop));

        let err = splice_bottom_strip(&top, &top[..top.len() / 2]).unwrap_err();
        assert!(!err.is_empty());

        let frame_mismatch = synthetic_access_unit(
            20,
            4,
            SyntheticPps::default(),
            SyntheticSlice { nal_header: 0x41, frame_num: 1, ..SyntheticSlice::default() },
        );
        let err = splice_bottom_strip(&top, &frame_mismatch).unwrap_err();
        assert!(err.contains(&SpliceIncompatReason::SliceMismatch));
    }

    #[test]
    fn diagnostic_serialization_is_compact_and_pii_free() {
        let unit = synthetic_access_unit(20, 20, SyntheticPps::default(), SyntheticSlice::default());
        let diagnostic = analyze_access_unit(&unit);
        let json = serde_json::to_string(&diagnostic).unwrap();
        assert!(!json.contains('\n'));
        assert!(!json.contains(' '));
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let object = value.as_object().unwrap();
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "compatible",
                "deblocking_idc",
                "entropy_coding",
                "height_px",
                "level_idc",
                "max_widget_rows_mb",
                "mode",
                "num_ref_frames",
                "profile_idc",
                "reasons",
                "width_px",
            ]
        );
        assert_eq!(object.get("compatible").and_then(serde_json::Value::as_bool), Some(true));
        assert_eq!(object.get("mode").and_then(serde_json::Value::as_str), Some("bottom_strip_splice"));
        assert_eq!(object.get("entropy_coding").and_then(serde_json::Value::as_str), Some("cavlc"));
        // Every leaf is a number, boolean, null, or fixed enum token.
        for (key, leaf) in object {
            if key == "reasons" {
                for reason in leaf.as_array().unwrap() {
                    assert!(reason.is_string());
                    assert!(reason.as_str().unwrap().chars().all(|c| c.is_ascii_lowercase() || c == '_'));
                }
            } else if key == "mode" || key == "entropy_coding" {
                assert!(leaf.is_null() || leaf.is_string());
            } else {
                assert!(leaf.is_boolean() || leaf.is_number() || leaf.is_null(), "{key}: {leaf}");
            }
        }
    }

    #[test]
    fn experimental_mode_helpers_are_default_off() {
        assert_eq!(experimental_splice_mode_from_value(None), ExperimentalSpliceMode::Off);
        assert_eq!(experimental_splice_mode_from_value(Some("0")), ExperimentalSpliceMode::Off);
        assert_eq!(experimental_splice_mode_from_value(Some("yes")), ExperimentalSpliceMode::Off);
        assert_eq!(
            experimental_splice_mode_from_value(Some("diagnostics")),
            ExperimentalSpliceMode::DiagnosticsOnly
        );
        assert_eq!(
            experimental_splice_mode_from_value(Some("1")),
            ExperimentalSpliceMode::BottomStripExperimental
        );
        assert_eq!(
            experimental_splice_mode_from_value(Some("bottom-strip")),
            ExperimentalSpliceMode::BottomStripExperimental
        );
    }

    fn openh264_frame(width: usize, height: usize, luma_offset: u8) -> Vec<u8> {
        use openh264::encoder::{Encoder, EncoderConfig, FrameRate, Level, Profile, RateControlMode};
        use openh264::formats::YUVBuffer;
        use openh264::OpenH264API;

        let config = EncoderConfig::new()
            .profile(Profile::Baseline)
            .level(Level::Level_3_1)
            .rate_control_mode(RateControlMode::Off)
            .skip_frames(false)
            .max_frame_rate(FrameRate::from_hz(30.0));
        let mut encoder = Encoder::with_api_config(OpenH264API::from_source(), config).unwrap();
        let mut yuv = vec![128u8; width * height * 3 / 2];
        for y in 0..height {
            for x in 0..width {
                yuv[y * width + x] = luma_offset.wrapping_add(((x + y) % 32) as u8);
            }
        }
        let frame = YUVBuffer::from_vec(yuv, width, height);
        let bitstream = encoder.encode(&frame).unwrap();
        bitstream.to_vec()
    }

    fn force_deblocking_disabled(access_unit: &[u8]) -> Result<Vec<u8>, Vec<SpliceIncompatReason>> {
        let inspection = inspect_access_unit(access_unit);
        let blocking: Vec<_> = inspection
            .reasons
            .iter()
            .copied()
            .filter(|reason| *reason != SpliceIncompatReason::DeblockingNotDisabled)
            .collect();
        if !blocking.is_empty() {
            return Err(blocking);
        }
        let Some((sps, sps_raw)) = inspection.sps else {
            return Err(vec![SpliceIncompatReason::MissingSpsPps]);
        };
        let Some((pps, pps_raw)) = inspection.pps else {
            return Err(vec![SpliceIncompatReason::MissingSpsPps]);
        };
        let Some((slice, _)) = inspection.slice else {
            return Err(vec![SpliceIncompatReason::NoSlices]);
        };
        let _ = (&sps, &pps);
        let (Some(start), Some(end)) = (slice.deblocking_start_bit, slice.deblocking_end_bit) else {
            return Err(vec![SpliceIncompatReason::DeblockingNotDisabled]);
        };
        let mut w = BitWriter::new();
        w.copy_bits_from(&slice.rbsp, 0, start).map_err(|_| vec![SpliceIncompatReason::MalformedNal])?;
        w.write_ue(1).map_err(|_| vec![SpliceIncompatReason::MalformedNal])?;
        w.copy_bits_from(&slice.rbsp, end, slice.meaningful_bits).map_err(|_| vec![SpliceIncompatReason::MalformedNal])?;
        w.align_zero().map_err(|_| vec![SpliceIncompatReason::MalformedNal])?;
        let rbsp = w.into_bytes();
        let payload = ebsp_from_rbsp(&rbsp).map_err(|_| vec![SpliceIncompatReason::MalformedNal])?;
        let mut patched_slice = vec![slice.nal_header];
        patched_slice.extend_from_slice(&payload);
        Ok(annex_b(&[sps_raw, pps_raw, patched_slice]))
    }

    #[test]
    fn openh264_decodes_spliced_synthetic_frame() {
        use openh264::decoder::Decoder;
        use openh264::formats::YUVSource;

        let top_raw = openh264_frame(320, 320, 16);
        let widget_raw = openh264_frame(320, 64, 96);
        let top = force_deblocking_disabled(&top_raw).unwrap();
        let widget = force_deblocking_disabled(&widget_raw).unwrap();
        let top_diag = analyze_access_unit(&top);
        let widget_diag = analyze_access_unit(&widget);
        assert!(top_diag.compatible, "top reasons: {:?}", top_diag.reasons);
        assert!(widget_diag.compatible, "widget reasons: {:?}", widget_diag.reasons);

        let spliced = splice_bottom_strip(&top, &widget).unwrap();
        assert_eq!(spliced.height_px, 384);

        let mut decoder = Decoder::new().unwrap();
        let decoded = decoder
            .decode(&spliced.annex_b)
            .unwrap()
            .expect("spliced synthetic frame should decode");
        assert_eq!(decoded.dimensions(), (320, 384));
    }
}
