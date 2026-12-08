//! Conversion to the existing car-facing frame abstraction. This is not a
//! transmitter or a grant to display. No runtime call sites are enabled.
use crate::airplay::{Error, MirrorMedia, TimedFrame};
use bytes::{Bytes, BytesMut};
use catplay_carplay::clock::{MediaClockBox, NtpU64};
use catplay_carplay::video::{AvccConfig, AvccConfigExtended, EncodedVideoFrame};
use std::time::{Duration, Instant};

/// Bridge to the existing CatPlay synchronized clock and a uniquely owned
/// negotiated cipher callback. The receiver must authenticate/bind the
/// peer, select the actual supported wire cipher, and supply that callback.
/// The callback is never invoked for clear configuration or reports.
/// This does not introduce cryptography or accept a plaintext fallback.
pub struct ClockBoundMirrorMedia<D> {
    clock: MediaClockBox,
    decrypt: D,
    max_skew: Duration,
}

impl<D> ClockBoundMirrorMedia<D> {
    pub fn new(clock: MediaClockBox, decrypt: D, max_skew: Duration) -> Result<Self, Error> {
        if max_skew.is_zero() || max_skew > Duration::from_secs(2) {
            return Err(Error::Clock);
        }
        Ok(Self { clock, decrypt, max_skew })
    }
}

impl<D: FnMut(&mut [u8]) -> Result<(), Error>> MirrorMedia for ClockBoundMirrorMedia<D> {
    fn decrypt_picture(&mut self, payload: &mut [u8]) -> Result<(), Error> {
        (self.decrypt)(payload)
    }

    fn presentation_time(&mut self, sender_timestamp: u64, now: Instant) -> Result<Instant, Error> {
        checked_remote_pts(self.clock.as_ref(), sender_timestamp, now, self.max_skew)
    }
}

pub(crate) fn checked_remote_pts(
    clock: &dyn catplay_carplay::clock::MediaClock,
    sender_timestamp: u64,
    now: Instant,
    max_skew: Duration,
) -> Result<Instant, Error> {
    if !clock.is_synchronized() {
        return Err(Error::Clock);
    }
    let remote_now = clock.encode_remote(now).ok_or(Error::Clock)?;
    let timestamp = NtpU64(sender_timestamp);
    // Reject implausible values before calling the existing Instant
    // conversion. Use the same signed NTP domain as MediaClockSession;
    // a discontinuity across its signed boundary is not interpolated.
    if NtpU64::diff_in_nanos(timestamp, remote_now).unsigned_abs() > max_skew.as_nanos() {
        return Err(Error::Clock);
    }
    let pts = clock.decode_remote(timestamp).ok_or(Error::Clock)?;
    if now
        .saturating_duration_since(pts)
        .max(pts.saturating_duration_since(now))
        > max_skew
    {
        return Err(Error::Clock);
    }
    Ok(pts)
}

/// Must come from the negotiated head-unit capability policy, not an
/// assumption that all H.264 profiles and dimensions are interchangeable.
#[derive(Debug, Clone, Copy)]
pub struct H264Capabilities {
    pub max_width: u32,
    pub max_height: u32,
    pub max_level: u8,
    pub baseline: bool,
    pub main: bool,
    pub high: bool,
}

/// Preserve the source generation across conversion. The screen owner must
/// check it again at enqueue, serialization and actual transport write.
pub struct PreparedFrame {
    pub epoch: u64,
    pub frame: EncodedVideoFrame,
}

pub fn prepare_video(incoming: TimedFrame, capabilities: H264Capabilities, video_latency: Duration) -> Result<PreparedFrame, Error> {
    let config = incoming.frame.configuration();
    let (width, height) = (config.width(), config.height());
    let supported = match config.profile() {
        66 => capabilities.baseline,
        77 => capabilities.main,
        100 => capabilities.high,
        _ => false,
    };
    if !supported || width > capabilities.max_width || height > capabilities.max_height || config.level() > capabilities.max_level {
        return Err(Error::Unsupported);
    }
    let config = AvccConfigExtended {
        hevc: false,
        avcc: AvccConfig {
            nal_size_len: 4,
            sps_pps: config.annex_b().to_vec(),
        },
        video_latency,
        width,
        height,
        respect_timestamps: true,
        view_rect: None,
    };
    let keyframe = incoming.frame.is_keyframe();
    // The Vec is uniquely owned; Bytes -> BytesMut normally transfers the
    // allocation without copying. The fallback preserves correctness.
    let data = Bytes::from(incoming.frame.into_annex_b())
        .try_into_mut()
        .unwrap_or_else(|b| BytesMut::from(b.as_ref()));
    Ok(PreparedFrame {
        epoch: incoming.epoch,
        frame: EncodedVideoFrame {
            pts: incoming.pts.into(),
            width,
            height,
            data,
            config: Some(config),
            nal_offsets: None,
            is_keyframe: Some(keyframe),
            header_buf: BytesMut::new(),
            chacha_tag_buf: BytesMut::new(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::airplay::{Limits, StreamId, VideoIngress};
    use std::time::Instant;

    #[test]
    fn clock_bridge_uses_real_unsynchronized_clock_without_fallback() {
        use catplay_carplay::clock::MediaClockSession;
        let mut bridge = ClockBoundMirrorMedia::new(
            Box::new(MediaClockSession::new()),
            |_: &mut [u8]| Ok(()),
            Duration::from_millis(500),
        )
        .unwrap();
        assert_eq!(bridge.presentation_time(0, Instant::now()), Err(Error::Clock));
    }

    #[test]
    fn clock_bridge_rejects_discontinuity_and_preserves_synchronized_pts() {
        use catplay_carplay::clock::{MediaClock, NtpU64};
        struct FixtureClock {
            base: Instant,
        }
        impl MediaClock for FixtureClock {
            fn is_synchronized(&self) -> bool {
                true
            }
            fn decode_remote(&self, pts: NtpU64) -> Option<Instant> {
                let nanos = u64::try_from(pts.as_nanos()).ok()?;
                self.base.checked_add(Duration::from_nanos(nanos))
            }
            fn decode_local(&self, pts: NtpU64) -> Instant {
                self.decode_remote(pts).unwrap()
            }
            fn encode_local(&self, pts: Instant) -> NtpU64 {
                NtpU64::from_monotonic_nanos(pts.saturating_duration_since(self.base).as_nanos() as i128)
            }
            fn encode_remote(&self, pts: Instant) -> Option<NtpU64> {
                Some(self.encode_local(pts))
            }
        }
        let base = Instant::now();
        let now = base + Duration::from_millis(100);
        let mut bridge = ClockBoundMirrorMedia::new(
            Box::new(FixtureClock { base }),
            |p: &mut [u8]| {
                p[0] ^= 1;
                Ok(())
            },
            Duration::from_millis(500),
        )
        .unwrap();
        // Exactly representable in NTP fixed-point (1/8 s).
        let remote = NtpU64::from_monotonic_nanos(125_000_000);
        assert_eq!(bridge.presentation_time(remote.0, now), Ok(base + Duration::from_millis(125)));
        assert_eq!(bridge.presentation_time(u64::MAX / 2, now), Err(Error::Clock));
        let mut bytes = [42];
        bridge.decrypt_picture(&mut bytes).unwrap();
        assert_eq!(bytes, [43]);
    }

    fn packet(seq: u16, timestamp: u32, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![128, 224];
        p.extend(seq.to_be_bytes());
        p.extend(timestamp.to_be_bytes());
        p.extend(42u32.to_be_bytes());
        p.extend(payload);
        p
    }
    fn picture() -> TimedFrame {
        let data = include_bytes!("../../../experiments/airplay/sample.h264");
        let mut indices: Vec<_> = data
            .windows(4)
            .enumerate()
            .filter_map(|(i, w)| (w == [0, 0, 0, 1]).then_some(i))
            .collect();
        indices.push(data.len());
        let mut stap = vec![0x78];
        for pair in indices.windows(2) {
            let nal = &data[pair[0] + 4..pair[1]];
            if matches!(nal[0] & 31, 7 | 8 | 5) {
                stap.extend((nal.len() as u16).to_be_bytes());
                stap.extend(nal);
            }
        }
        let now = Instant::now();
        let mut i = VideoIngress::new(
            17,
            StreamId::new(42, 96).unwrap(),
            Limits::default(),
            Duration::from_millis(75),
            Duration::from_millis(500),
        )
        .unwrap();
        i.push(17, &packet(0, 0, &[0x41, 1]), now).unwrap();
        i.push(17, &packet(1, 3000, &stap), now).unwrap().unwrap()
    }
    fn caps() -> H264Capabilities {
        H264Capabilities {
            max_width: 320,
            max_height: 240,
            max_level: 30,
            baseline: true,
            main: false,
            high: false,
        }
    }

    #[test]
    fn constructs_real_carplay_frame_without_foreign_headers() {
        let incoming = picture();
        let pts = incoming.pts;
        let expected = incoming.frame.annex_b().to_vec();
        let out = prepare_video(incoming, caps(), Duration::from_millis(75)).unwrap();
        assert_eq!(out.epoch, 17);
        assert_eq!(out.frame.pts.0, pts);
        assert_eq!((out.frame.width, out.frame.height), (320, 240));
        assert_eq!(&out.frame.data[..], &expected);
        assert!(out.frame.is_known_keyframe());
        assert!(out.frame.header_buf.is_empty() && out.frame.chacha_tag_buf.is_empty());
        let cfg = out.frame.config.unwrap();
        assert!(!cfg.hevc);
        assert_eq!(cfg.avcc.nal_size_len, 4);
        assert_eq!(cfg.avcc.sps_pps[4] & 31, 7);
        assert!(catplay_carplay::video::avcc_config_serialize(&cfg.avcc).is_some());
    }
    #[test]
    fn refuses_capability_mismatch() {
        let mut c = caps();
        c.max_width = 319;
        assert!(matches!(prepare_video(picture(), c, Duration::ZERO), Err(Error::Unsupported)));
        let mut c = caps();
        c.baseline = false;
        assert!(matches!(prepare_video(picture(), c, Duration::ZERO), Err(Error::Unsupported)));
        let mut c = caps();
        c.max_level = 29;
        assert!(matches!(prepare_video(picture(), c, Duration::ZERO), Err(Error::Unsupported)));
    }
}
