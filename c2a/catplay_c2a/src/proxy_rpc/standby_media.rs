//! Inactive receiver sinks. No downstream transport, capture, decoding,
//! background task or media queue. These are deliberately not wired into
//! live admission until the owner can explicitly select a connected peer.
#![allow(dead_code)]
use async_trait::async_trait;
use catplay_carplay::{
    audio::{AudioPlayer, AudioPlayerEvent, AudioRecorder, AudioRecorderControl,
        AudioRecorderEvent, AudioStreamBasicDescription, RingConsumer, RingProducer},
    rtsp_frame::{RtspError, RtspResult},
    screen::rx::ScreenReceiverSink,
    video::EncodedVideoFrame,
};
use catplay_util::AsyncShutdown;

#[derive(Default)]
pub(super) struct StandbyScreen;

#[async_trait]
impl ScreenReceiverSink for StandbyScreen {
    async fn init(&mut self) -> RtspResult<()> { Ok(()) }
    async fn process_frame(&mut self, _frame: EncodedVideoFrame) -> RtspResult<()> { Ok(()) }
}
impl AsyncShutdown for StandbyScreen {}

#[derive(Default)]
pub(super) struct StandbyPlayer {
    ring: Option<RingConsumer<i16>>,
    stopped: bool,
}

impl StandbyPlayer {
    fn drain(&mut self) {
        if let Some(ring) = self.ring.as_mut() {
            let readable = ring.stat().readable;
            ring.read_commit(readable);
        }
    }
}

impl AudioPlayer for StandbyPlayer {
    type Sample = i16;
    fn init(&mut self, ring: RingConsumer<i16>, _: AudioStreamBasicDescription) -> RtspResult<()> {
        if self.stopped || self.ring.is_some() { return Err(RtspError::Closed); }
        self.ring = Some(ring);
        self.drain();
        Ok(())
    }
    fn on_event(&mut self, event: AudioPlayerEvent) {
        if event == AudioPlayerEvent::Stop {
            self.stopped = true;
            self.ring.take();
        } else {
            // Discard even during latency/paused playback: standby never
            // retains samples for replay on selection.
            self.drain();
        }
    }
}

/// No microphone source, not even synthetic samples. Keep the encoder
/// paused. Whether an iPhone tolerates this while connected is unverified.
#[derive(Default)]
pub(super) struct StandbyMic {
    control: Option<AudioRecorderControl>,
    stopped: bool,
}
impl AudioRecorder for StandbyMic {
    type Sample = i16;
    fn init(&mut self, _ring: RingProducer<i16>, _: AudioStreamBasicDescription,
            control: AudioRecorderControl) -> RtspResult<()> {
        control.pause();
        if self.stopped || self.control.is_some() { return Err(RtspError::Closed); }
        self.control = Some(control);
        Ok(())
    }
    fn on_event(&mut self, event: AudioRecorderEvent) {
        if let Some(control) = self.control.as_ref() { control.pause(); }
        if event == AudioRecorderEvent::Stop {
            self.stopped = true;
            self.control.take();
        }
    }
}
impl Drop for StandbyMic {
    fn drop(&mut self) {
        if let Some(control) = self.control.take() { control.pause(); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use catplay_carplay::audio::RingBuffer;

    fn format() -> AudioStreamBasicDescription {
        AudioStreamBasicDescription::fill_pcm(48_000, 16, 16, 2, false)
    }

    #[test]
    fn standby_drains_without_buffering_or_replaying() {
        let (mut producer, consumer) = RingBuffer::spsc(64);
        let mut player = StandbyPlayer::default();
        player.init(consumer, format()).unwrap();
        for event in [AudioPlayerEvent::Anchor, AudioPlayerEvent::Start,
                      AudioPlayerEvent::Pause, AudioPlayerEvent::AddedDataToRing] {
            producer.write(&[1; 32]);
            player.on_event(event);
            assert_eq!(producer.stat().readable, 0);
        }
        player.on_event(AudioPlayerEvent::Stop);
        player.on_event(AudioPlayerEvent::Start);
        let (_, ring) = RingBuffer::spsc(64);
        assert!(player.init(ring, format()).is_err());
    }

    #[test]
    fn standby_mic_never_starts_or_writes_pcm() {
        let (producer, mut consumer) = RingBuffer::spsc(64);
        let control = AudioRecorderControl::default();
        let mut mic = StandbyMic::default();
        mic.init(producer, format(), control.clone()).unwrap();
        for event in [AudioRecorderEvent::Start, AudioRecorderEvent::DrainedDataFromRing,
                      AudioRecorderEvent::Pause, AudioRecorderEvent::Stop] {
            mic.on_event(event);
            assert!(!control.is_running());
            assert_eq!(consumer.stat().written, 0);
        }
        let (producer, _) = RingBuffer::spsc(64);
        assert!(mic.init(producer, format(), control).is_err());
    }
}
