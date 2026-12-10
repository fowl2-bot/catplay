//! Synthetic, source-shaped workload builders for the NCM model.
//!
//! Sizes and rates are explicit modelling assumptions, not target readings:
//! - audio datagram: 352 stereo i16 frames (4 bytes) + 64 B RTP/crypto/UDP/IPv6
//!   allowance = 1472 B every 7.333 ms at 48 kHz (352 frames per packet is the
//!   current PCM packetisation in the CatPlay RTP sender);
//! - video: 60 frame ticks/s, each a 70-datagram burst of 1448 B spaced 1 us,
//!   i.e. ~6.1 MB/s offered;
//! - control: one sparse 300 B datagram per second.
//!
//! The target kernel, NTB limits, link speed and request depth are unknown in
//! this repository, so no default here brackets a verified target value.

use crate::model::{Class, Config, Flow, NS_PER_SEC};

pub const MS: u64 = 1_000_000;
pub const SEC: u64 = NS_PER_SEC;

pub const AUDIO_FRAMES_PER_PACKET: u64 = 352;
pub const AUDIO_SAMPLE_RATE: u64 = 48_000;
pub const AUDIO_HEADER_ALLOWANCE: u64 = 64;
pub const AUDIO_DATAGRAM_BYTES: u64 = AUDIO_FRAMES_PER_PACKET * 4 + AUDIO_HEADER_ALLOWANCE;
pub const AUDIO_PERIOD: u64 = AUDIO_FRAMES_PER_PACKET * SEC / AUDIO_SAMPLE_RATE;

pub const VIDEO_FPS: u64 = 60;
pub const VIDEO_DATAGRAM_BYTES: u64 = 1448;
pub const VIDEO_BURST: u32 = 70;
pub const VIDEO_BURST_SPACING: u64 = 1_000;

pub const CONTROL_DATAGRAM_BYTES: u64 = 300;

fn ticks(seconds: u64, period: u64) -> u64 {
    seconds * SEC / period
}

pub fn audio(seconds: u64) -> Flow {
    Flow::periodic(Class::Audio, AUDIO_DATAGRAM_BYTES, AUDIO_PERIOD, ticks(seconds, AUDIO_PERIOD))
}

pub fn video(seconds: u64) -> Flow {
    Flow::burst(
        Class::Video,
        VIDEO_DATAGRAM_BYTES,
        SEC / VIDEO_FPS,
        VIDEO_BURST,
        VIDEO_BURST_SPACING,
        ticks(seconds, SEC / VIDEO_FPS),
    )
}

pub fn control(seconds: u64) -> Flow {
    Flow::periodic(Class::Control, CONTROL_DATAGRAM_BYTES, SEC, seconds)
}

pub fn base() -> Config {
    Config::default()
}

pub fn audio_only(seconds: u64) -> Config {
    Config {
        flows: vec![audio(seconds)],
        ..base()
    }
}

pub fn video_only(seconds: u64) -> Config {
    Config {
        flows: vec![video(seconds)],
        ..base()
    }
}

pub fn audio_video(seconds: u64) -> Config {
    Config {
        flows: vec![audio(seconds), video(seconds)],
        ..base()
    }
}

pub fn audio_video_control(seconds: u64) -> Config {
    Config {
        flows: vec![audio(seconds), video(seconds), control(seconds)],
        ..base()
    }
}

pub fn control_only(seconds: u64) -> Config {
    Config {
        flows: vec![control(seconds)],
        ..base()
    }
}

/// Same arrivals, slower modelled link: used to expose head-of-line effects.
pub fn constrained(config: Config, bytes_per_sec: u64) -> Config {
    Config {
        service_bytes_per_sec: bytes_per_sec,
        ..config
    }
}
