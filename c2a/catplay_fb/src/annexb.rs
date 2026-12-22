//! Pure Annex-B splitting and dashboard packet demux.
//!
//! The Cedrus V4L2 encoder advertises `HEADER_MODE=JOINED_WITH_1ST_FRAME`:
//! the first capture buffer contains SPS/PPS followed by the first IDR, and
//! later buffers contain a single IDR. The shared `catplay_encoder::H264Encoder`
//! contract emits one access unit per encode, with SPS/PPS preceding an IDR
//! whenever the backend has them. The dashboard keeps the parameter sets
//! separately for its AVCC config and keyframe cache, so
//! [`demux_annexb_packet`] separates them from the single IDR frame packet and
//! [`split_annexb_nals`] exposes the underlying splitter. A backend may emit an
//! IDR-only buffer, so the headers are optional.
//!
//! This is offline-only pure logic: it never opens a device and makes no
//! hardware claim. Three- and four-byte start codes are accepted; an
//! unexpected NAL type is an error instead of something silently forwarded
//! to the decoder.

const NAL_TYPE_IDR_SLICE: u8 = 5;
const NAL_TYPE_SPS: u8 = 7;
const NAL_TYPE_PPS: u8 = 8;

/// One Annex-B NAL unit borrowed from the input packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnnexBNal<'a> {
    raw: &'a [u8],
    start_code_len: usize,
    header: u8,
}

impl<'a> AnnexBNal<'a> {
    /// The NAL unit including its Annex-B start code.
    pub fn as_annexb(&self) -> &'a [u8] {
        self.raw
    }

    /// Length of the leading start code (3 or 4 bytes).
    pub fn start_code_len(&self) -> usize {
        self.start_code_len
    }

    /// The NAL unit payload without the start code.
    pub fn payload(&self) -> &'a [u8] {
        &self.raw[self.start_code_len..]
    }

    /// The NAL unit header byte.
    pub fn header(&self) -> u8 {
        self.header
    }

    /// The H.264 NAL unit type (`header & 0x1f`).
    pub fn nal_type(&self) -> u8 {
        self.header & 0x1f
    }
}

/// Why an Annex-B packet could not be split or demuxed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AnnexBError {
    #[error("empty Annex-B packet")]
    EmptyPacket,
    #[error("missing Annex-B start code")]
    MissingStartCode,
    #[error("empty NAL unit")]
    EmptyNalUnit,
    #[error("invalid NAL header: forbidden_zero_bit is set")]
    InvalidNalHeader,
    #[error("unexpected NAL type {nal_type}; expected SPS (7), PPS (8) and exactly one IDR (5)")]
    UnexpectedNalType { nal_type: u8 },
    #[error("expected exactly one IDR NAL unit, found {found}")]
    IdrCount { found: usize },
    #[error("SPS/PPS NAL unit after the IDR")]
    ParameterSetAfterFrame,
    #[error("duplicate SPS NAL unit")]
    DuplicateSps,
    #[error("duplicate PPS NAL unit")]
    DuplicatePps,
    #[error("SPS/PPS must appear together (sps present: {sps}, pps present: {pps})")]
    IncompleteParameterSets { sps: bool, pps: bool },
}

/// Find the next Annex-B start code at or after `from`.
///
/// Returns `(offset, length)`. A zero byte immediately before `00 00 01` is
/// part of a four-byte start code, but the search never reaches before
/// `from`, so the previous NAL boundary is preserved.
fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut index = from;
    while index + 3 <= data.len() {
        if data[index] == 0 && data[index + 1] == 0 && data[index + 2] == 1 {
            if index > from && data[index - 1] == 0 {
                return Some((index - 1, 4));
            }
            return Some((index, 3));
        }
        index += 1;
    }
    None
}

fn push_nal<'a>(nals: &mut Vec<AnnexBNal<'a>>, raw: &'a [u8], start_code_len: usize) -> Result<(), AnnexBError> {
    let payload = &raw[start_code_len..];
    let Some(&header) = payload.first() else {
        return Err(AnnexBError::EmptyNalUnit);
    };
    if header & 0x80 != 0 {
        return Err(AnnexBError::InvalidNalHeader);
    }
    nals.push(AnnexBNal {
        raw,
        start_code_len,
        header,
    });
    Ok(())
}

/// Split an Annex-B byte stream into its NAL units.
///
/// Accepts three- and four-byte start codes, including mixed forms, and
/// multiple NAL units in one packet. Leading zero bytes are allowed; any
/// other byte before the first start code, an empty NAL unit, or a set
/// `forbidden_zero_bit` is an error.
pub fn split_annexb_nals(data: &[u8]) -> Result<Vec<AnnexBNal<'_>>, AnnexBError> {
    if data.is_empty() {
        return Err(AnnexBError::EmptyPacket);
    }

    let (mut start, mut start_code_len) = find_start_code(data, 0).ok_or(AnnexBError::MissingStartCode)?;
    if data[..start].iter().any(|&byte| byte != 0) {
        return Err(AnnexBError::MissingStartCode);
    }

    let mut nals = Vec::new();
    loop {
        let payload_start = start + start_code_len;
        match find_start_code(data, payload_start) {
            Some((next_start, next_len)) => {
                push_nal(&mut nals, &data[start..next_start], start_code_len)?;
                start = next_start;
                start_code_len = next_len;
            }
            None => {
                push_nal(&mut nals, &data[start..], start_code_len)?;
                break;
            }
        }
    }
    Ok(nals)
}

/// One access unit demuxed into optional parameter sets and a single IDR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DemuxedAnnexBPacket<'a> {
    headers: Vec<AnnexBNal<'a>>,
    frame: AnnexBNal<'a>,
}

impl<'a> DemuxedAnnexBPacket<'a> {
    /// SPS/PPS NAL units in their original packet order; empty for an IDR-only buffer.
    pub fn headers(&self) -> &[AnnexBNal<'a>] {
        &self.headers
    }

    /// The single IDR NAL unit.
    pub fn frame(&self) -> AnnexBNal<'a> {
        self.frame
    }

    /// Consume the packet into `(headers, frame)`.
    pub fn into_parts(self) -> (Vec<AnnexBNal<'a>>, AnnexBNal<'a>) {
        (self.headers, self.frame)
    }
}

/// Split one encoder access unit into SPS/PPS headers and exactly one IDR.
///
/// This is the shape the dashboard needs: the SPS/PPS (when present) feed the
/// AVCC config and keyframe cache, while the single IDR is the frame packet.
/// A packet with no IDR, more than one IDR, a parameter set after the IDR,
/// duplicate or partial parameter sets, or any NAL type other than SPS, PPS
/// or IDR is rejected.
pub fn demux_annexb_packet(data: &[u8]) -> Result<DemuxedAnnexBPacket<'_>, AnnexBError> {
    let nals = split_annexb_nals(data)?;

    let mut headers = Vec::new();
    let mut sps = false;
    let mut pps = false;
    let mut frame = None;
    let mut idr_count = 0usize;
    let mut seen_idr = false;

    for nal in nals {
        match nal.nal_type() {
            NAL_TYPE_SPS => {
                if seen_idr {
                    return Err(AnnexBError::ParameterSetAfterFrame);
                }
                if sps {
                    return Err(AnnexBError::DuplicateSps);
                }
                sps = true;
                headers.push(nal);
            }
            NAL_TYPE_PPS => {
                if seen_idr {
                    return Err(AnnexBError::ParameterSetAfterFrame);
                }
                if pps {
                    return Err(AnnexBError::DuplicatePps);
                }
                pps = true;
                headers.push(nal);
            }
            NAL_TYPE_IDR_SLICE => {
                seen_idr = true;
                idr_count += 1;
                if frame.is_none() {
                    frame = Some(nal);
                }
            }
            nal_type => return Err(AnnexBError::UnexpectedNalType { nal_type }),
        }
    }

    if idr_count != 1 {
        return Err(AnnexBError::IdrCount { found: idr_count });
    }
    if sps != pps {
        return Err(AnnexBError::IncompleteParameterSets { sps, pps });
    }
    let frame = frame.ok_or(AnnexBError::IdrCount { found: idr_count })?;

    Ok(DemuxedAnnexBPacket { headers, frame })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SC4: &[u8] = &[0, 0, 0, 1];
    const SC3: &[u8] = &[0, 0, 1];

    fn nal(start_code: &[u8], header: u8, body: &[u8]) -> Vec<u8> {
        let mut out = start_code.to_vec();
        out.push(header);
        out.extend_from_slice(body);
        out
    }

    fn packet(parts: &[Vec<u8>]) -> Vec<u8> {
        parts.concat()
    }

    fn sps() -> Vec<u8> {
        nal(SC4, 0x67, &[0x42, 0x00, 0x1e])
    }

    fn pps() -> Vec<u8> {
        nal(SC4, 0x68, &[0xce, 0x3c])
    }

    fn idr() -> Vec<u8> {
        nal(SC4, 0x65, &[0x88, 0x84])
    }

    #[test]
    fn splits_multi_nal_packet_with_four_byte_start_codes() {
        let data = packet(&[sps(), pps(), idr()]);
        let nals = split_annexb_nals(&data).unwrap();

        assert_eq!(nals.len(), 3);
        assert_eq!(nals.iter().map(|nal| nal.nal_type()).collect::<Vec<_>>(), vec![7, 8, 5]);
        assert!(nals.iter().all(|nal| nal.start_code_len() == 4));
        assert_eq!(nals[0].payload(), &[0x67, 0x42, 0x00, 0x1e]);
        assert_eq!(nals[2].as_annexb(), idr());
    }

    #[test]
    fn splits_three_byte_start_codes() {
        let data = packet(&[
            nal(SC3, 0x67, &[0x42, 0x00, 0x1e]),
            nal(SC3, 0x68, &[0xce, 0x3c]),
            nal(SC3, 0x65, &[0x88, 0x84]),
        ]);
        let nals = split_annexb_nals(&data).unwrap();

        assert_eq!(nals.len(), 3);
        assert!(nals.iter().all(|nal| nal.start_code_len() == 3));
        assert_eq!(nals[1].payload(), &[0x68, 0xce, 0x3c]);
    }

    #[test]
    fn splits_mixed_start_code_lengths() {
        let data = packet(&[nal(SC4, 0x67, &[0x42]), nal(SC3, 0x68, &[0xce]), nal(SC4, 0x65, &[0x88])]);
        let nals = split_annexb_nals(&data).unwrap();

        assert_eq!(
            nals.iter()
                .map(|nal| nal.start_code_len())
                .collect::<Vec<_>>(),
            vec![4, 3, 4]
        );
        assert_eq!(nals.iter().map(|nal| nal.nal_type()).collect::<Vec<_>>(), vec![7, 8, 5]);
    }

    #[test]
    fn allows_leading_zero_padding() {
        let mut data = vec![0, 0];
        data.extend_from_slice(&sps());
        let nals = split_annexb_nals(&data).unwrap();

        assert_eq!(nals.len(), 1);
        assert_eq!(nals[0].start_code_len(), 4);
        assert_eq!(nals[0].as_annexb(), sps());
    }

    #[test]
    fn rejects_empty_packet_missing_start_code_and_leading_data() {
        assert_eq!(split_annexb_nals(&[]), Err(AnnexBError::EmptyPacket));
        assert_eq!(split_annexb_nals(&[0x65, 0x88, 0x84]), Err(AnnexBError::MissingStartCode));
        assert_eq!(split_annexb_nals(&[0x12, 0, 0, 1, 0x65, 0x88]), Err(AnnexBError::MissingStartCode));
    }

    #[test]
    fn rejects_empty_nal_units() {
        // Two adjacent start codes: the first NAL has no payload.
        assert_eq!(split_annexb_nals(&[0, 0, 1, 0, 0, 1, 0x65, 0x88]), Err(AnnexBError::EmptyNalUnit));
        // A start code with nothing after it.
        assert_eq!(split_annexb_nals(&[0, 0, 1]), Err(AnnexBError::EmptyNalUnit));
    }

    #[test]
    fn rejects_forbidden_zero_bit() {
        assert_eq!(split_annexb_nals(&[0, 0, 1, 0xe5, 0x88]), Err(AnnexBError::InvalidNalHeader));
    }

    #[test]
    fn demux_separates_headers_from_the_single_idr() {
        let data = packet(&[sps(), pps(), idr()]);
        let demuxed = demux_annexb_packet(&data).unwrap();

        assert_eq!(
            demuxed
                .headers()
                .iter()
                .map(|nal| nal.nal_type())
                .collect::<Vec<_>>(),
            vec![7, 8]
        );
        assert_eq!(demuxed.frame().nal_type(), 5);

        let (headers, frame) = demuxed.into_parts();
        assert_eq!(
            headers
                .iter()
                .map(|nal| nal.as_annexb().to_vec())
                .collect::<Vec<_>>(),
            vec![sps(), pps()]
        );
        assert_eq!(frame.as_annexb(), idr());
    }

    #[test]
    fn demux_accepts_idr_only_packet() {
        let data = idr();
        let demuxed = demux_annexb_packet(&data).unwrap();

        assert!(demuxed.headers().is_empty());
        assert_eq!(demuxed.frame().nal_type(), 5);
    }

    #[test]
    fn demux_handles_three_byte_start_codes() {
        let data = packet(&[
            nal(SC3, 0x67, &[0x42, 0x00, 0x1e]),
            nal(SC3, 0x68, &[0xce, 0x3c]),
            nal(SC3, 0x65, &[0x88, 0x84, 0x84]),
        ]);
        let demuxed = demux_annexb_packet(&data).unwrap();

        assert_eq!(demuxed.headers().len(), 2);
        assert!(
            demuxed
                .headers()
                .iter()
                .all(|nal| nal.start_code_len() == 3)
        );
        assert_eq!(demuxed.frame().start_code_len(), 3);
        assert_eq!(demuxed.frame().payload(), &[0x65, 0x88, 0x84, 0x84]);
    }

    #[test]
    fn demux_rejects_missing_or_multiple_idrs() {
        let headers_only = packet(&[sps(), pps()]);
        assert_eq!(demux_annexb_packet(&headers_only), Err(AnnexBError::IdrCount { found: 0 }));

        let two_idrs = packet(&[idr(), idr()]);
        assert_eq!(demux_annexb_packet(&two_idrs), Err(AnnexBError::IdrCount { found: 2 }));
    }

    #[test]
    fn demux_rejects_unexpected_nal_types() {
        for nal_type in [0u8, 1, 6, 9] {
            let data = packet(&[idr(), nal(SC4, 0x60 | nal_type, &[0xaa])]);
            assert_eq!(demux_annexb_packet(&data), Err(AnnexBError::UnexpectedNalType { nal_type }));
        }
    }

    #[test]
    fn demux_rejects_parameter_sets_after_the_idr() {
        assert_eq!(
            demux_annexb_packet(&packet(&[idr(), sps()])),
            Err(AnnexBError::ParameterSetAfterFrame)
        );
        assert_eq!(
            demux_annexb_packet(&packet(&[idr(), pps()])),
            Err(AnnexBError::ParameterSetAfterFrame)
        );
    }

    #[test]
    fn demux_rejects_duplicate_and_incomplete_parameter_sets() {
        assert_eq!(demux_annexb_packet(&packet(&[sps(), sps(), idr()])), Err(AnnexBError::DuplicateSps));
        assert_eq!(demux_annexb_packet(&packet(&[pps(), pps(), idr()])), Err(AnnexBError::DuplicatePps));
        assert_eq!(
            demux_annexb_packet(&packet(&[sps(), idr()])),
            Err(AnnexBError::IncompleteParameterSets { sps: true, pps: false })
        );
        assert_eq!(
            demux_annexb_packet(&packet(&[pps(), idr()])),
            Err(AnnexBError::IncompleteParameterSets { sps: false, pps: true })
        );
    }

    fn nal_source_range(nal: &AnnexBNal<'_>, packet: &[u8]) -> std::ops::Range<usize> {
        let start = (nal.as_annexb().as_ptr() as usize) - (packet.as_ptr() as usize);
        start..start + nal.as_annexb().len()
    }

    #[test]
    fn split_is_deterministic_and_does_not_mutate_the_input() {
        let data = packet(&[sps(), pps(), idr()]);
        let original = data.clone();

        fn measure(nals: Vec<AnnexBNal<'_>>) -> Vec<(usize, u8, Vec<u8>)> {
            nals.into_iter()
                .map(|nal| (nal.start_code_len(), nal.nal_type(), nal.as_annexb().to_vec()))
                .collect()
        }
        let first = measure(split_annexb_nals(&data).unwrap());
        let second = measure(split_annexb_nals(&data).unwrap());

        assert_eq!(first, second);
        assert_eq!(data, original, "splitting only borrows the packet");
    }

    #[test]
    fn demuxed_nals_borrow_disjoint_ranges_of_the_packet() {
        let data = packet(&[sps(), pps(), idr()]);
        let demuxed = demux_annexb_packet(&data).unwrap();

        let ranges = demuxed
            .headers()
            .iter()
            .chain(std::iter::once(&demuxed.frame()))
            .map(|nal| nal_source_range(nal, &data))
            .collect::<Vec<_>>();

        // Every view is inside the packet, in packet order, and no two views
        // overlap: headers and frame are independent slices, not shared state.
        assert_eq!(ranges.len(), 3);
        for range in &ranges {
            assert!(range.end <= data.len());
        }
        for pair in ranges.windows(2) {
            assert!(pair[0].end <= pair[1].start, "demuxed NAL views must not overlap: {pair:?}");
        }

        let (headers, frame) = demuxed.into_parts();
        assert_eq!(headers[0].as_annexb(), sps());
        assert_eq!(headers[1].as_annexb(), pps());
        assert_eq!(frame.as_annexb(), idr());
    }

    #[test]
    fn independent_packets_produce_independent_views() {
        let first = packet(&[sps(), pps(), idr()]);
        let mut second = packet(&[sps(), pps(), idr()]);

        let first_nals = split_annexb_nals(&first).unwrap();
        let second_nals = split_annexb_nals(&second).unwrap();
        assert_eq!(
            first_nals
                .iter()
                .map(|nal| nal.as_annexb().to_vec())
                .collect::<Vec<_>>(),
            second_nals
                .iter()
                .map(|nal| nal.as_annexb().to_vec())
                .collect::<Vec<_>>()
        );
        for (a, b) in first_nals.iter().zip(&second_nals) {
            assert_ne!(
                a.as_annexb().as_ptr(),
                b.as_annexb().as_ptr(),
                "equal NALs from separate packets must not alias"
            );
        }

        // Replacing one packet's bytes leaves the other packet's views intact.
        drop(second_nals);
        second.fill(0);
        assert_eq!(first_nals[2].as_annexb(), idr());
        assert!(second.iter().all(|&byte| byte == 0));
    }
}
