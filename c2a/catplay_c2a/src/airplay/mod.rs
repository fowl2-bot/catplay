//! Bounded offline-testable ingress for unprotected H.264 mirroring.
//!
//! This module does not listen on a network or authorize vehicle output.
//! A caller must authenticate and bind the receiver, establish a fresh source
//! epoch, and enforce the car's screen ownership and safety policy.
#![forbid(unsafe_code)]

mod audio;
mod audio_timeline;
mod authority_feed;
mod clock;
mod h264;
mod handoff;
mod idle_clip;
mod ingress;
mod ipc;
mod mirror;
mod mirror_session;
mod native;
mod output;
mod ownership;
#[cfg(unix)]
mod receiver;
mod rtp;
mod session;
mod socket;
mod unit;

pub use audio::{AUDIO_CHANNELS, AUDIO_RATE, AudioBlock, AudioIngress};
pub use audio_timeline::{AudioHandoff, AudioTimeline, PcmFormat, TimedPcm};
pub use clock::VideoClock;
pub use h264::{ConfigGate, Configuration, VideoFrame};
pub use handoff::{HandoffQueue, Invalidation};
pub use idle_clip::{CLIP_FPS, CLIP_HEIGHT, CLIP_NAMES, CLIP_WIDTH, IdleClip, MAX_CLIP_BYTES, MAX_CLIP_FRAMES};
#[cfg(test)]
pub(crate) use idle_clip::test_clip;
pub use ingress::{TimedFrame, VideoIngress};
pub use ipc::{FramedRtp, ReadEvent};
pub use mirror::{MirrorDecoder, MirrorRecord};
pub use mirror_session::{MirrorEvent, MirrorMedia, NativeMirrorSession};
pub use native::NativeVideoIngress;
pub use native::verify_initial_avcc;
pub use output::{ScreenWireWriter, WriteIdentity, WriteProgress};
pub use ownership::{DisplayOwnership, DisplayPhase};
#[cfg(unix)]
pub use receiver::{ReceiverChild, UxPlayPlan};
pub use rtp::{Depacketizer, Limits, Packet, StreamId};
pub use session::{Authority, Eligibility, SessionConfig, VideoSession};
pub use socket::{MediaSocket, SocketRead};
pub use unit::AccessUnit;

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Header,
    PayloadType,
    ForeignStream,
    Sequence,
    Timestamp,
    Packetization,
    Nal,
    Budget,
    Configuration,
    Unsupported,
    KeyframeRequired,
    Clock,
    Epoch,
    Permission,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Header => "invalid media packet header",
            Self::PayloadType => "unexpected RTP payload type",
            Self::ForeignStream => "unexpected RTP SSRC",
            Self::Sequence => "RTP sequence discontinuity",
            Self::Timestamp => "RTP timestamp changed before access-unit boundary",
            Self::Packetization => "invalid or unsupported H.264 packetization",
            Self::Nal => "invalid NAL unit",
            Self::Budget => "ingress budget exceeded",
            Self::Configuration => "invalid or missing codec configuration",
            Self::Unsupported => "unsupported codec feature",
            Self::KeyframeRequired => "fresh IDR required",
            Self::Permission => "missing, expired or denied screen authority",
            Self::Epoch => "stale or invalidated receiver generation",
            Self::Clock => "invalid media clock discontinuity",
        })
    }
}

impl std::error::Error for Error {}

pub use authority_feed::{AuthorityPublisher, AuthorityReader};
