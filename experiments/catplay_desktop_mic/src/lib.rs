//! Desktop microphone capture for CatPlay.
//!
//! Scope: bounded, preallocated PCM handoff into the existing `AudioRecorder`
//! protocol path. No disk recording, no live device tests in this crate.
//! Capture backends are opt-in and must not start before negotiated stream start.

mod microphone;
mod stall;

#[cfg(feature = "cpal-capture")]
mod cpal_backend;

pub use microphone::{
    CaptureError, CaptureGate, CaptureGuard, MicrophoneBackend, MicrophoneCapture, MicrophoneConfig, MicrophoneDevice, MicrophoneLease,
    MicrophonePermission, MicrophoneSource, PcmFormat, PcmSampleConverter, SyntheticMicrophoneSource,
    write_samples_to_ring, write_silence_to_ring,
};

#[cfg(feature = "cpal-capture")]
pub use cpal_backend::CpalMicrophoneSource;
