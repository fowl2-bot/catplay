//! Test-only qualification model. Not the production HEVC admission policy.
//! Input fixture is in decode order, with original container PTS and DTS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Picture {
    Idr,
    Cra,
    Radl,
    Rasl,
    Other,
}

pub(super) struct Unit {
    pub pts: u64,
    pub dts: i64,
    pub bytes: Vec<u8>,
}

pub(super) fn fixture() -> Vec<Unit> {
    include_str!("fixtures/hevc_open_gop.txt")
        .lines()
        .map(|line| {
            let mut fields = line.split_whitespace();
            let pts = fields.next().unwrap().parse().unwrap();
            let dts = fields.next().unwrap().parse().unwrap();
            let hex = fields.next().unwrap();
            assert!(fields.next().is_none() && hex.len() % 2 == 0);
            let bytes = (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                .collect();
            Unit { pts, dts, bytes }
        })
        .collect()
}

/// Classify complete, single-layer access units with normalized four-byte
/// start codes. This validates headers and slice boundaries only, not POC,
/// slice syntax, reference lists or SPS/PPS semantics. Test helper only.
pub(super) fn classify(bytes: &[u8]) -> Option<Picture> {
    let starts: Vec<_> = bytes
        .windows(4)
        .enumerate()
        .filter_map(|(i, w)| (w == [0, 0, 0, 1]).then_some(i))
        .collect();
    if starts.first() != Some(&0) {
        return None;
    }
    let mut vcl = None;
    for (i, start) in starts.iter().copied().enumerate() {
        let nal = bytes.get(start + 4..starts.get(i + 1).copied().unwrap_or(bytes.len()))?;
        if nal.len() < 2 || nal[0] & 0x81 != 0 || nal[1] & 0xf8 != 0 || nal[1] & 7 == 0 {
            return None;
        }
        let kind = (nal[0] >> 1) & 63;
        if kind > 31 {
            continue;
        }
        let first = *nal.get(2)? & 0x80 != 0;
        if first != vcl.is_none() || vcl.is_some_and(|prior| prior != kind) {
            return None;
        }
        vcl = Some(kind);
    }
    match vcl? {
        19 | 20 => Some(Picture::Idr),
        21 => Some(Picture::Cra),
        6 | 7 => Some(Picture::Radl),
        8 | 9 => Some(Picture::Rasl),
        0..=5 => Some(Picture::Other),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Decision {
    Await,
    Decode,
    SuppressRasl,
    Reject,
}

/// Candidate CRA join policy, deliberately disconnected from the live path.
/// CRA while already synchronized must not suppress its associated RASL.
#[derive(Default)]
pub(super) struct Join {
    identity: Option<(u64, u64)>,
    synchronized: bool,
    leading: Option<bool>, // Some(true): CRA join; Some(false): continuous CRA
}
impl Join {
    pub fn observe(&mut self, owner: u64, generation: u64, picture: Picture) -> Decision {
        if self.identity != Some((owner, generation)) {
            *self = Self {
                identity: Some((owner, generation)),
                ..Default::default()
            };
        }
        if !self.synchronized {
            match picture {
                Picture::Idr => {
                    self.synchronized = true;
                    return Decision::Decode;
                }
                Picture::Cra => {
                    self.synchronized = true;
                    self.leading = Some(true);
                    return Decision::Decode;
                }
                _ => return Decision::Await,
            }
        }
        match picture {
            Picture::Cra => {
                self.leading = Some(false);
                Decision::Decode
            }
            Picture::Rasl => match self.leading {
                Some(true) => Decision::SuppressRasl,
                Some(false) => Decision::Decode,
                None => Decision::Reject,
            },
            Picture::Radl => Decision::Decode,
            Picture::Idr | Picture::Other => {
                self.leading = None;
                Decision::Decode
            }
        }
    }
}

#[test]
fn fixture_has_decode_order_pts_reversals_and_open_gops() {
    let units = fixture();
    assert_eq!(units.len(), 25);
    assert!(units.windows(2).all(|w| w[0].dts < w[1].dts));
    assert!(units.windows(2).any(|w| w[0].pts > w[1].pts));
    let pictures: Vec<_> = units.iter().map(|u| classify(&u.bytes).unwrap()).collect();
    assert_eq!(pictures[0], Picture::Idr);
    assert_eq!(pictures.iter().filter(|&&p| p == Picture::Cra).count(), 3);
    assert_eq!(pictures.iter().filter(|&&p| p == Picture::Rasl).count(), 3);
    let mut continuous = Join::default();
    assert!(
        pictures
            .iter()
            .all(|&p| continuous.observe(1, 1, p) == Decision::Decode)
    );
    let mut join = Join::default();
    let decisions: Vec<_> = pictures[7..]
        .iter()
        .map(|&p| join.observe(1, 1, p))
        .collect();
    assert_eq!(decisions[0], Decision::Decode);
    assert_eq!(decisions[1], Decision::SuppressRasl);
    assert_eq!(
        decisions
            .iter()
            .filter(|&&p| p == Decision::SuppressRasl)
            .count(),
        1
    );
    assert_eq!(decisions[9], Decision::Decode); // later CRA's RASL
}

#[test]
fn generation_owner_and_radl_do_not_leak_join_state() {
    use Picture::*;
    let mut gate = Join::default();
    assert_eq!(gate.observe(1, 1, Cra), Decision::Decode);
    assert_eq!(gate.observe(1, 1, Radl), Decision::Decode);
    assert_eq!(gate.observe(1, 1, Rasl), Decision::SuppressRasl);
    assert_eq!(gate.observe(1, 1, Other), Decision::Decode);
    assert_eq!(gate.observe(1, 1, Rasl), Decision::Reject);
    assert_eq!(gate.observe(1, 2, Other), Decision::Await);
    assert_eq!(gate.observe(1, 2, Cra), Decision::Decode);
    assert_eq!(gate.observe(2, 2, Rasl), Decision::Await);
    assert_eq!(gate.observe(2, 2, Idr), Decision::Decode);
    assert_eq!(gate.observe(2, 2, Cra), Decision::Decode);
    assert_eq!(gate.observe(2, 2, Rasl), Decision::Decode);
}

#[test]
fn rejects_malformed_mixed_and_multi_picture_units() {
    let unit = |kind: u8, first: bool| vec![0, 0, 0, 1, kind << 1, 1, if first { 128 } else { 64 }];
    assert_eq!(classify(&unit(21, true)), Some(Picture::Cra));
    let mut multi = unit(21, true);
    multi.extend(unit(21, false));
    assert_eq!(classify(&multi), Some(Picture::Cra));
    for second in [unit(8, false), unit(21, true)] {
        let mut mixed = unit(21, true);
        mixed.extend(second);
        assert_eq!(classify(&mixed), None);
    }
    for bad in [
        vec![0, 0, 0, 1, 42, 0, 128],
        vec![0, 0, 0, 1, 43, 1, 128],
        vec![0, 0, 0, 1, 42, 1],
        unit(21, false),
        unit(22, true),
    ] {
        assert_eq!(classify(&bad), None);
    }
}

#[test]
fn current_queue_rejects_reorder_without_changing_production_gate() {
    let mut queue = crate::VideoQueue::new(64, 64 * 1024);
    queue.start(1);
    let units = fixture();
    let frame = |i: usize| crate::Frame {
        codec: crate::VideoCodec::HevcMain,
        ownership_epoch: 1,
        generation: 1,
        pts_us: units[i].pts,
        keyframe: i == 0,
        annex_b: units[i].bytes.clone(),
    };
    assert_eq!(queue.push(frame(0)), crate::Admission::Accepted);
    assert_eq!(queue.push(frame(1)), crate::Admission::Accepted);
    assert_eq!(queue.push(frame(2)), crate::Admission::ResetAndRequestKeyframe);
    assert_eq!(queue.depth(), 0);
    assert_eq!(queue.stats().invalid_timestamps, 1);
    assert_eq!(queue.push(frame(7)), crate::Admission::AwaitingKeyframe);
}
