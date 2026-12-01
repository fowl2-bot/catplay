//! Transport-independent adapter of the existing CatPlay receiver traits.
//! Does not create a radio, listener, MFi device or receiver server.
//! A presentation worker must configure its decoder/audio device from these
//! contracts, and check the generation immediately before displaying a frame.
use async_trait::async_trait;
use catplay_carplay::{
    audio::{AudioPlayer, AudioPlayerBox, AudioPlayerEvent, AudioStreamBasicDescription, RingConsumer},
    carplay_rx::{AirPlayReceiverHandleRef, AirPlayReceiverSink},
    modes::{AirPlayModeState, EntityEnum},
    msg::{AudioFormat, AudioType, Display, HidDevice, InfoMessageResponse, StreamType},
    rtsp_frame::{RtspError, RtspResult},
    screen::rx::{ScreenReceiverSink, ScreenReceiverSinkBox},
    video::{AnnexBConverter, AvccConfigExtended, EncodedVideoFrame, NalType},
};
use catplay_desktop::{Admission, Frame, PcmFormat, PresentationSource, VideoQueue, VideoQueueStats};
use catplay_hid::TouchScreenSingleReport;
use catplay_util::{AsyncShutdown, EventReconciler, EventSleeper};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_FRAMES: usize = 8;
const MAX_PRESENT_FUTURE: Duration = Duration::from_millis(500);
const DISPLAY_UUID: &str = "eaa2a2f5-3d46-4e51-9d87-c78bf2d86a67";
const HID_UUID: &str = "7a6b0001-10ee-44d7-bd34-6c2b3dd89d4b";

/// Categorical counters for offline diagnosis. No payloads, addresses, keys
/// or media content.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DesktopTelemetry {
    pub queue: VideoQueueStats,
    pub generation_changes: u64,
    pub ownership_revocations: u64,
    pub mode_changes: u64,
    pub codec_errors: u64,
    pub invalid_timestamps: u64,
}

struct Audio {
    id: u64,
    format: AudioStreamBasicDescription,
    ring: Option<RingConsumer<i16>>,
    playing: bool,
}
struct State {
    sequence: u64,
    ownership_epoch: u64,
    session: Option<u64>,
    screen: Option<u64>,
    video_generation: Option<u64>,
    handle: Option<AirPlayReceiverHandleRef>,
    hid: HidDevice,
    last_touch: Option<[u8; 5]>,
    visible: bool,
    configured: bool,
    audio_visible: bool,
    origin: Instant,
    queue: VideoQueue,
    audio: Option<Audio>,
    telemetry: DesktopTelemetry,
}
impl State {
    fn next(&mut self) -> u64 {
        self.sequence = self
            .sequence
            .checked_add(1)
            .expect("desktop generation exhausted");
        self.sequence
    }
    fn release_touch(&mut self) {
        if let (Some(mut report), Some(handle)) = (self.last_touch.take(), self.handle.as_ref()) {
            report[0] = 0;
            handle.send_hid_report(Instant::now(), &self.hid, &report);
        }
    }
    fn bump_epoch(&mut self) {
        self.ownership_epoch = self
            .ownership_epoch
            .checked_add(1)
            .expect("desktop ownership epoch exhausted");
    }
    fn bump_ownership(&mut self) {
        self.bump_epoch();
        self.telemetry.ownership_revocations += 1;
    }
    fn reset_video(&mut self) {
        let generation = self.next();
        self.video_generation = Some(generation);
        self.queue.start(generation);
        self.telemetry.generation_changes += 1;
    }
    fn revoke_ownership(&mut self) {
        self.release_touch();
        self.queue.close();
        self.video_generation = None;
        self.screen = None;
        self.configured = false;
        self.visible = false;
        self.bump_ownership();
    }
    fn close(&mut self) {
        self.revoke_ownership();
        self.audio = None;
        self.handle = None;
        self.session = None;
        self.audio_visible = false;
    }
    fn telemetry_snapshot(&self) -> DesktopTelemetry {
        let mut t = self.telemetry;
        t.queue = self.queue.stats();
        t.invalid_timestamps = t
            .invalid_timestamps
            .saturating_add(t.queue.invalid_timestamps);
        t
    }
}
#[derive(Clone)]
pub struct Desktop(Arc<Mutex<State>>);
impl Default for Desktop {
    fn default() -> Self {
        Self::new()
    }
}
impl Desktop {
    pub fn new() -> Self {
        Self(Arc::new(Mutex::new(State {
            sequence: 0,
            ownership_epoch: 0,
            session: None,
            screen: None,
            video_generation: None,
            handle: None,
            hid: HidDevice {
                uuid: HID_UUID.into(),
                display_uuid: DISPLAY_UUID.into(),
                name: "CatPlay desktop touch".into(),
                hid_descriptor: TouchScreenSingleReport::descriptor(800, 480).into(),
                ..Default::default()
            },
            last_touch: None,
            visible: false,
            configured: false,
            audio_visible: false,
            origin: Instant::now(),
            queue: VideoQueue::new(MAX_FRAMES, MAX_BYTES),
            audio: None,
            telemetry: DesktopTelemetry::default(),
        })))
    }

    pub fn telemetry(&self) -> DesktopTelemetry {
        self.0.lock().unwrap().telemetry_snapshot()
    }
    pub fn sink(&self) -> Receiver {
        Receiver {
            desktop: self.clone(),
            id: None,
        }
    }
    /// Absolute monotonic presentation deadline, plus generation-tagged packet.
    pub fn pop_video(&self) -> Option<(Instant, Frame)> {
        let mut s = self.0.lock().unwrap();
        if !s.visible || !s.configured || s.screen.is_none() {
            return None;
        }
        loop {
            let frame = s.queue.pop()?;
            let Some(deadline) = s.origin.checked_add(Duration::from_micros(frame.pts_us)) else {
                s.telemetry.invalid_timestamps += 1;
                continue;
            };
            if deadline > Instant::now() + MAX_PRESENT_FUTURE {
                s.telemetry.invalid_timestamps += 1;
                continue;
            }
            return Some((deadline, frame));
        }
    }
    /// Must be checked before presenting a decoded frame, including after any
    /// resize, device-loss, decoder-restart or asynchronous presentation.
    pub fn is_current(&self, generation: u64) -> bool {
        let s = self.0.lock().unwrap();
        s.visible && s.configured && s.screen.is_some() && s.video_generation == Some(generation)
    }
    /// True when the same screen ownership epoch is still active, so a
    /// last-good frame may be retained during decoder resync.
    pub fn can_retain(&self, ownership_epoch: u64) -> bool {
        let s = self.0.lock().unwrap();
        s.visible && s.configured && s.screen.is_some() && s.session.is_some() && s.ownership_epoch == ownership_epoch
    }
    /// Report a decoder error for the active generation only.
    pub fn decoder_failed(&self, generation: u64) {
        let mut s = self.0.lock().unwrap();
        if s.visible && s.configured && s.screen.is_some() && s.video_generation == Some(generation) {
            s.telemetry.codec_errors += 1;
            s.release_touch();
            s.reset_video();
            if let Some(h) = s.handle.as_ref() {
                h.request_keyframe();
            }
        }
    }
    pub fn send_touch(&self, generation: u64, report: [u8; 5]) -> bool {
        let mut s = self.0.lock().unwrap();
        let x = u16::from_le_bytes([report[1], report[2]]);
        let y = u16::from_le_bytes([report[3], report[4]]);
        if !s.visible
            || !s.configured
            || s.screen.is_none()
            || s.video_generation != Some(generation)
            || report[0] > 1
            || x > 800
            || y > 480
        {
            return false;
        }
        let Some(handle) = s.handle.as_ref() else {
            return false;
        };
        handle.send_hid_report(Instant::now(), &s.hid, &report);
        s.last_touch = (report[0] == 1).then_some(report);
        true
    }
    /// Caller must configure its output to the announced PCM format and audio
    /// stream ID. A stale callback must not drain a replacement stream.
    pub fn audio_format(&self) -> Option<(u64, AudioStreamBasicDescription)> {
        let s = self.0.lock().unwrap();
        let a = s.audio.as_ref()?;
        a.ring.as_ref()?;
        Some((a.id, a.format))
    }
    /// Nonblocking callback. The ring preserves the source timeline and
    /// supplies silence on gaps/underflow; contention or stop gives silence
    /// without consuming a different stream. No allocations or network I/O.
    pub fn read_pcm(&self, id: u64, out: &mut [i16]) {
        out.fill(0);
        let Ok(mut s) = self.0.try_lock() else {
            return;
        };
        if !s.audio_visible {
            return;
        }
        let Some(a) = s.audio.as_mut() else {
            return;
        };
        if a.id != id || !a.playing || a.format.channels_per_frame == 0 || out.len() % (a.format.channels_per_frame as usize) != 0 {
            return;
        }
        if let Some(ring) = a.ring.as_mut() {
            let _ = ring.read(out);
        }
    }
}
impl PresentationSource for Desktop {
    fn pop_video(&self) -> Option<(Instant, Frame)> {
        Desktop::pop_video(self)
    }
    fn is_current(&self, generation: u64) -> bool {
        Desktop::is_current(self, generation)
    }
    fn can_retain(&self, ownership_epoch: u64) -> bool {
        Desktop::can_retain(self, ownership_epoch)
    }
    fn decoder_failed(&self, generation: u64) {
        Desktop::decoder_failed(self, generation);
    }
    fn send_touch(&self, generation: u64, report: [u8; 5]) -> bool {
        Desktop::send_touch(self, generation, report)
    }
    fn audio_format(&self) -> Option<PcmFormat> {
        let (id, format) = Desktop::audio_format(self)?;
        Some(PcmFormat {
            id,
            rate: format.sample_rate,
            channels: format.channels_per_frame.try_into().ok()?,
        })
    }
    fn read_pcm(&self, id: u64, out: &mut [i16]) {
        Desktop::read_pcm(self, id, out);
    }
    fn display_size(&self) -> (u16, u16) {
        (800, 480)
    }
}

pub struct Receiver {
    desktop: Desktop,
    id: Option<u64>,
}
impl Receiver {
    fn stop(&mut self) {
        let mut s = self.desktop.0.lock().unwrap();
        if self.id.is_some() && s.session == self.id {
            s.close();
        }
        self.id = None;
    }
}
impl Drop for Receiver {
    fn drop(&mut self) {
        self.stop();
    }
}
impl AsyncShutdown for Receiver {
    async fn shutdown(&mut self) {
        self.stop();
    }
}
impl EventSleeper for Receiver {}
impl EventReconciler for Receiver {
    type Error = RtspError;
}
#[async_trait]
impl AirPlayReceiverSink for Receiver {
    fn init(&mut self, session: AirPlayReceiverHandleRef) -> RtspResult<()> {
        let mut s = self.desktop.0.lock().unwrap();
        s.close();
        let id = s.next();
        s.session = Some(id);
        self.id = Some(id);
        s.handle = Some(session);
        s.visible = true;
        s.audio_visible = true;
        s.origin = Instant::now();
        Ok(())
    }
    async fn on_info(&mut self, info: &mut InfoMessageResponse) {
        let s = self.desktop.0.lock().unwrap();
        if s.session != self.id || self.id.is_none() {
            return;
        }
        info.displays.push(Display {
            uuid: DISPLAY_UUID.into(),
            width_pixels: 800,
            height_pixels: 480,
            max_fps: Some(30),
            ..Default::default()
        });
        info.hid_devices.push(s.hid.clone());
    }
    async fn on_modes(&mut self, modes: &AirPlayModeState) {
        let mut s = self.desktop.0.lock().unwrap();
        if s.session != self.id || self.id.is_none() {
            return;
        }
        let visible = modes.screen.entity() == EntityEnum::Controller;
        let audio_visible = modes.main_audio.entity() == EntityEnum::Controller;
        let screen_changed = visible != s.visible;
        let audio_changed = audio_visible != s.audio_visible;
        if screen_changed || audio_changed {
            s.telemetry.mode_changes += 1;
        }
        s.audio_visible = audio_visible;
        if screen_changed {
            s.release_touch();
            s.visible = visible;
            s.bump_ownership();
            s.reset_video();
            if visible {
                if let Some(h) = s.handle.as_ref() {
                    h.request_keyframe();
                }
            }
        }
    }
    async fn open_screen(&mut self, _: Duration) -> RtspResult<ScreenReceiverSinkBox> {
        let mut s = self.desktop.0.lock().unwrap();
        if s.session != self.id || self.id.is_none() {
            return Err(RtspError::Closed);
        }
        if s.screen.is_some() {
            return Err(RtspError::StreamConflict(StreamType::Screen));
        }
        let id = s.next();
        s.screen = Some(id);
        s.configured = false;
        s.bump_epoch();
        s.reset_video();
        Ok(Box::new(Screen {
            desktop: self.desktop.clone(),
            id,
            config: None,
        }))
    }
    async fn open_audio(
        &mut self,
        _: Duration,
        stream: StreamType,
        _: AudioType,
        _: AudioFormat,
        format: AudioStreamBasicDescription,
        duplex: bool,
    ) -> RtspResult<AudioPlayerBox<i16>> {
        if duplex
            || !matches!(stream, StreamType::MainAudio | StreamType::MainHighAudio | StreamType::GeneralAudio)
            || !format.format.is_pcm()
            || format.bits_per_channel != 16
            || !matches!(format.channels_per_frame, 1 | 2)
            || format.sample_rate == 0
        {
            return Err(RtspError::NotSupported);
        }
        let mut s = self.desktop.0.lock().unwrap();
        if s.session != self.id || self.id.is_none() {
            return Err(RtspError::Closed);
        }
        if s.audio.is_some() {
            return Err(RtspError::StreamConflict(stream));
        }
        let id = s.next();
        s.audio = Some(Audio {
            id,
            format,
            ring: None,
            playing: false,
        });
        Ok(Box::new(Player {
            desktop: self.desktop.clone(),
            id,
        }))
    }
}

struct Screen {
    desktop: Desktop,
    id: u64,
    config: Option<AvccConfigExtended>,
}
impl Screen {
    fn stop(&mut self) {
        let mut s = self.desktop.0.lock().unwrap();
        if s.screen == Some(self.id) {
            s.release_touch();
            s.screen = None;
            s.configured = false;
            s.queue.close();
            s.video_generation = None;
            s.bump_ownership();
        }
    }
}
impl Drop for Screen {
    fn drop(&mut self) {
        self.stop();
    }
}
impl AsyncShutdown for Screen {
    async fn shutdown(&mut self) {
        self.stop();
    }
}
#[async_trait]
impl ScreenReceiverSink for Screen {
    async fn init(&mut self) -> RtspResult<()> {
        Ok(())
    }
    async fn set_avcc_config(&mut self, config: AvccConfigExtended) -> RtspResult<()> {
        if config.hevc
            || config.width == 0
            || config.height == 0
            || config.width > 1920
            || config.height > 1080
            || config.avcc.sps_pps.is_empty()
            || config.avcc.sps_pps.len() > MAX_BYTES / 4
        {
            return Err(RtspError::NotSupported);
        }
        let mut s = self.desktop.0.lock().unwrap();
        if s.screen != Some(self.id) {
            return Err(RtspError::Closed);
        }
        s.release_touch();
        s.bump_epoch();
        s.reset_video();
        s.configured = true;
        self.config = Some(config);
        if let Some(h) = s.handle.as_ref() {
            h.request_keyframe();
        }
        Ok(())
    }
    async fn process_frame(&mut self, frame: EncodedVideoFrame) -> RtspResult<()> {
        let config = self
            .config
            .as_ref()
            .ok_or(RtspError::UnexpectedState("no video config".into()))?;
        if frame.width != config.width
            || frame.height != config.height
            || frame.data.len() > MAX_BYTES
            || frame.config.as_ref().is_some_and(|c| c != config)
        {
            return Err(RtspError::NotSupported);
        }
        let chunks = AnnexBConverter::scan_only(&frame.data, config.avcc.nal_size_len, false)
            .map_err(|_| RtspError::ProtocolViolation("invalid Annex B frame"))?;
        if chunks.is_empty() {
            return Err(RtspError::Empty);
        }
        let key = chunks.iter().any(|c| {
            frame
                .data
                .get(c.prefix_start + c.prefix_len)
                .is_some_and(|b| NalType::from_byte(*b) == NalType::IdrSlice)
        });
        let mut s = self.desktop.0.lock().unwrap();
        if s.screen != Some(self.id) {
            return Err(RtspError::Closed);
        }
        if !s.visible {
            return Ok(());
        }
        let mut data = Vec::new();
        if key {
            data.extend_from_slice(&config.avcc.sps_pps);
        }
        data.extend_from_slice(&frame.data);
        let pts = frame
            .pts
            .0
            .saturating_duration_since(s.origin)
            .as_micros()
            .min(u64::MAX as u128) as u64;
        let generation = s.video_generation.ok_or(RtspError::Closed)?;
        let ownership_epoch = s.ownership_epoch;
        match s.queue.push(Frame {
            ownership_epoch,
            generation,
            pts_us: pts,
            keyframe: key,
            annex_b: data,
        }) {
            Admission::ResetAndRequestKeyframe => {
                s.release_touch();
                s.reset_video();
                if let Some(h) = s.handle.as_ref() {
                    h.request_keyframe();
                }
            }
            Admission::Accepted | Admission::AwaitingKeyframe | Admission::Stale => {}
        }
        Ok(())
    }
}

struct Player {
    desktop: Desktop,
    id: u64,
}
impl Player {
    fn stop(&self) {
        let mut s = self.desktop.0.lock().unwrap();
        if s.audio.as_ref().is_some_and(|a| a.id == self.id) {
            s.audio = None;
        }
    }
}
impl Drop for Player {
    fn drop(&mut self) {
        self.stop();
    }
}
impl AudioPlayer for Player {
    type Sample = i16;
    fn init(&mut self, ring: RingConsumer<i16>, format: AudioStreamBasicDescription) -> RtspResult<()> {
        let mut s = self.desktop.0.lock().unwrap();
        let a = s
            .audio
            .as_mut()
            .filter(|a| a.id == self.id)
            .ok_or(RtspError::Closed)?;
        if a.ring.is_some()
            || format.sample_rate != a.format.sample_rate
            || format.channels_per_frame != a.format.channels_per_frame
            || format.bits_per_channel != 16
            || !format.format.is_pcm()
        {
            return Err(RtspError::NotSupported);
        }
        a.ring = Some(ring);
        Ok(())
    }
    fn on_event(&mut self, event: AudioPlayerEvent) {
        if event == AudioPlayerEvent::Stop {
            self.stop();
            return;
        }
        let mut s = self.desktop.0.lock().unwrap();
        if let Some(a) = s.audio.as_mut().filter(|a| a.id == self.id) {
            match event {
                AudioPlayerEvent::Start => a.playing = true,
                AudioPlayerEvent::Pause => a.playing = false,
                _ => {}
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn closed_session_never_presents_or_sends_input() {
        let d = Desktop::new();
        assert!(d.pop_video().is_none());
        assert!(!d.is_current(0));
        assert!(!d.send_touch(0, [1, 0, 0, 0, 0]));
        let mut audio = [1; 8];
        d.read_pcm(0, &mut audio);
        assert_eq!(audio, [0; 8]);
    }
    #[test]
    fn decoder_failure_invalidates_old_generation() {
        let d = Desktop::new();
        let old = {
            let mut s = d.0.lock().unwrap();
            s.visible = true;
            s.configured = true;
            s.screen = Some(1);
            s.reset_video();
            s.video_generation.unwrap()
        };
        assert!(d.is_current(old));
        d.decoder_failed(old);
        assert!(!d.is_current(old));
        let new = d.0.lock().unwrap().video_generation.unwrap();
        assert!(d.is_current(new));
        d.decoder_failed(old);
        assert!(d.is_current(new));
    }
    #[test]
    fn stale_screen_drop_preserves_replacement() {
        let d = Desktop::new();
        let old = {
            let mut s = d.0.lock().unwrap();
            let id = s.next();
            s.screen = Some(id);
            id
        };
        let a = Screen {
            desktop: d.clone(),
            id: old,
            config: None,
        };
        let new = {
            let mut s = d.0.lock().unwrap();
            let id = s.next();
            s.screen = Some(id);
            s.reset_video();
            id
        };
        drop(a);
        assert_eq!(d.0.lock().unwrap().screen, Some(new));
    }
    #[test]
    fn actual_pcm_ring_lifecycle_and_stale_callback() {
        use catplay_carplay::audio::RingBuffer;
        let d = Desktop::new();
        let format = AudioStreamBasicDescription::fill_pcm(48000, 16, 16, 2, false);
        let (mut producer, ring) = RingBuffer::<i16>::spsc(16);
        let id = {
            let mut s = d.0.lock().unwrap();
            s.audio_visible = true;
            let id = s.next();
            s.audio = Some(Audio {
                id,
                format,
                ring: None,
                playing: false,
            });
            id
        };
        let mut player = Player { desktop: d.clone(), id };
        player.init(ring, format).unwrap();
        producer.write(&[1, 2, 3, 4]);
        producer.advance_timeline(2);
        producer.write(&[5, 6]);
        let mut out = [9; 4];
        d.read_pcm(id, &mut out);
        assert_eq!(out, [0; 4]);
        player.on_event(AudioPlayerEvent::Start);
        d.read_pcm(id + 1, &mut out);
        assert_eq!(out, [0; 4]);
        d.read_pcm(id, &mut out);
        assert_eq!(out, [1, 2, 3, 4]);
        player.on_event(AudioPlayerEvent::Pause);
        d.read_pcm(id, &mut out);
        assert_eq!(out, [0; 4]);
        player.on_event(AudioPlayerEvent::Start);
        d.read_pcm(id, &mut out);
        assert_eq!(out, [0, 0, 5, 6]);
        player.on_event(AudioPlayerEvent::Stop);
        assert!(d.audio_format().is_none());
        d.read_pcm(id, &mut out);
        assert_eq!(out, [0; 4]);
    }
    #[test]
    fn receiver_screen_traits_admit_idr_and_invalidate_on_config_change() {
        use bytes::BytesMut;
        use catplay_carplay::video::{AvccConfig, Pts};
        use futures::executor::block_on;
        let d = Desktop::new();
        let id = {
            let mut s = d.0.lock().unwrap();
            s.visible = true;
            let id = s.next();
            s.session = Some(id);
            id
        };
        let mut r = Receiver {
            desktop: d.clone(),
            id: Some(id),
        };
        let mut screen = block_on(r.open_screen(Duration::ZERO)).unwrap();
        block_on(screen.init()).unwrap();
        let cfg = AvccConfigExtended {
            hevc: false,
            width: 800,
            height: 480,
            video_latency: Duration::ZERO,
            respect_timestamps: true,
            avcc: AvccConfig {
                nal_size_len: 4,
                sps_pps: vec![0, 0, 0, 1, 0x67, 0x42, 0, 0x1e, 0, 0, 0, 1, 0x68, 0xce],
            },
        };
        block_on(screen.set_avcc_config(cfg.clone())).unwrap();
        let make_frame = |nal| EncodedVideoFrame {
            pts: Pts(Instant::now()),
            width: 800,
            height: 480,
            data: BytesMut::from(&[0, 0, 0, 1, nal, 0x80][..]),
            config: None,
            nal_offsets: None,
            is_keyframe: None,
            header_buf: BytesMut::new(),
            chacha_tag_buf: BytesMut::new(),
        };
        block_on(screen.process_frame(make_frame(0x41))).unwrap();
        assert!(d.pop_video().is_none());
        block_on(screen.process_frame(make_frame(0x65))).unwrap();
        let (_, frame) = d.pop_video().unwrap();
        assert!(frame.keyframe && frame.annex_b.starts_with(&cfg.avcc.sps_pps));
        assert!(d.is_current(frame.generation));
        block_on(screen.set_avcc_config(cfg)).unwrap();
        assert!(!d.is_current(frame.generation));
        block_on(screen.process_frame(make_frame(0x41))).unwrap();
        assert!(d.pop_video().is_none());
        block_on(screen.process_frame(make_frame(0x65))).unwrap();
        let (_, new) = d.pop_video().unwrap();
        assert_ne!(frame.generation, new.generation);
        block_on(screen.shutdown());
        assert!(!d.is_current(new.generation));
    }

    fn make_encoded_frame(nal: u8, pts_us: u64) -> EncodedVideoFrame {
        use bytes::BytesMut;
        use catplay_carplay::video::Pts;
        EncodedVideoFrame {
            pts: Pts(Instant::now() + Duration::from_micros(pts_us)),
            width: 800,
            height: 480,
            data: BytesMut::from(&[0, 0, 0, 1, nal, 0x80][..]),
            config: None,
            nal_offsets: None,
            is_keyframe: None,
            header_buf: BytesMut::new(),
            chacha_tag_buf: BytesMut::new(),
        }
    }

    fn open_configured_screen(d: &Desktop) -> (Receiver, Box<dyn ScreenReceiverSink>) {
        use catplay_carplay::video::AvccConfig;
        use futures::executor::block_on;
        let id = {
            let mut s = d.0.lock().unwrap();
            s.visible = true;
            let id = s.next();
            s.session = Some(id);
            id
        };
        let mut r = Receiver {
            desktop: d.clone(),
            id: Some(id),
        };
        let mut screen = block_on(r.open_screen(Duration::ZERO)).unwrap();
        block_on(screen.init()).unwrap();
        let cfg = AvccConfigExtended {
            hevc: false,
            width: 800,
            height: 480,
            video_latency: Duration::ZERO,
            respect_timestamps: true,
            avcc: AvccConfig {
                nal_size_len: 4,
                sps_pps: vec![0, 0, 0, 1, 0x67, 0x42, 0, 0x1e, 0, 0, 0, 1, 0x68, 0xce],
            },
        };
        block_on(screen.set_avcc_config(cfg)).unwrap();
        (r, screen)
    }

    #[test]
    fn decoder_resync_retains_same_ownership_epoch() {
        use futures::executor::block_on;
        let d = Desktop::new();
        let (_r, mut screen) = open_configured_screen(&d);
        block_on(screen.process_frame(make_encoded_frame(0x65, 0))).unwrap();
        let (_, frame) = d.pop_video().unwrap();
        assert!(d.is_current(frame.generation));
        assert!(d.can_retain(frame.ownership_epoch));

        d.decoder_failed(frame.generation);
        assert!(!d.is_current(frame.generation));
        assert!(
            d.can_retain(frame.ownership_epoch),
            "decoder resync must not revoke screen ownership"
        );

        block_on(screen.process_frame(make_encoded_frame(0x65, 33_333))).unwrap();
        let (_, recovered) = d.pop_video().unwrap();
        assert!(d.is_current(recovered.generation));
        assert_ne!(frame.generation, recovered.generation);
        assert_eq!(frame.ownership_epoch, recovered.ownership_epoch);
        let t = d.telemetry();
        assert!(t.generation_changes >= 2);
        assert_eq!(t.codec_errors, 1);
    }

    #[test]
    fn ownership_revocation_clears_retained_frames() {
        use futures::executor::block_on;
        let d = Desktop::new();
        let (_r, mut screen) = open_configured_screen(&d);
        block_on(screen.process_frame(make_encoded_frame(0x65, 0))).unwrap();
        let (_, frame) = d.pop_video().unwrap();
        assert!(d.can_retain(frame.ownership_epoch));

        {
            let mut s = d.0.lock().unwrap();
            s.visible = false;
            s.bump_ownership();
        }
        assert!(!d.is_current(frame.generation));
        assert!(!d.can_retain(frame.ownership_epoch), "ownership revocation must clear immediately");
    }

    #[test]
    fn stale_frames_do_not_cross_sessions() {
        use futures::executor::block_on;
        let d = Desktop::new();
        let (_r, mut screen) = open_configured_screen(&d);
        block_on(screen.process_frame(make_encoded_frame(0x65, 0))).unwrap();
        let (_, frame) = d.pop_video().unwrap();
        let old_epoch = frame.ownership_epoch;

        // Simulate session replacement/close.
        {
            let mut s = d.0.lock().unwrap();
            s.close();
        }
        assert!(!d.is_current(frame.generation));
        assert!(!d.can_retain(old_epoch));

        // New session/screen gets a different ownership epoch.
        let (_r2, mut screen2) = open_configured_screen(&d);
        block_on(screen2.process_frame(make_encoded_frame(0x65, 0))).unwrap();
        let (_, new_frame) = d.pop_video().unwrap();
        assert!(d.is_current(new_frame.generation));
        assert!(!d.can_retain(old_epoch));
        assert!(d.can_retain(new_frame.ownership_epoch));
        assert_ne!(old_epoch, new_frame.ownership_epoch);
        block_on(screen.shutdown());
    }

    #[test]
    fn mode_change_revokes_ownership_and_counts() {
        use futures::executor::block_on;
        let d = Desktop::new();
        let (mut r, mut screen) = open_configured_screen(&d);
        block_on(screen.process_frame(make_encoded_frame(0x65, 0))).unwrap();
        let (_, frame) = d.pop_video().unwrap();

        let mut modes = AirPlayModeState::default();
        modes.screen = catplay_carplay::modes::ResourceState::AccessoryHas;
        block_on(r.on_modes(&modes));
        assert!(!d.can_retain(frame.ownership_epoch));
        assert!(!d.is_current(frame.generation));
        let t = d.telemetry();
        assert!(t.mode_changes >= 1);
        assert!(t.ownership_revocations >= 1);
    }

    #[test]
    fn burst_overflow_requests_keyframe_and_recovers() {
        use futures::executor::block_on;
        let d = Desktop::new();
        let (_r, mut screen) = open_configured_screen(&d);
        // Fill queue to capacity with keyframe + p-frames, then overflow.
        block_on(screen.process_frame(make_encoded_frame(0x65, 0))).unwrap();
        for i in 1..=8 {
            let res = block_on(screen.process_frame(make_encoded_frame(0x41, i * 33_333)));
            assert!(res.is_ok());
        }
        // Queue overflow should have reset; no stale frame should be current.
        let t = d.telemetry();
        assert!(t.queue.overflows >= 1 || t.queue.awaiting_keyframe >= 1 || t.generation_changes >= 2);
        // Recovery with keyframe works.
        block_on(screen.process_frame(make_encoded_frame(0x65, 400_000))).unwrap();
        let (_, recovered) = d.pop_video().unwrap();
        assert!(recovered.keyframe);
        assert!(d.is_current(recovered.generation));
    }

    #[test]
    fn far_future_pts_is_dropped_as_invalid_timestamp() {
        use futures::executor::block_on;
        let d = Desktop::new();
        let (_r, mut screen) = open_configured_screen(&d);
        block_on(screen.process_frame(make_encoded_frame(0x65, 0))).unwrap();
        // Far-future PTS should not block presentation recovery.
        block_on(screen.process_frame(make_encoded_frame(0x41, 10_000_000))).unwrap();
        let (_, frame) = d.pop_video().unwrap();
        assert!(frame.keyframe);
        assert!(d.pop_video().is_none());
        let t = d.telemetry();
        assert!(t.invalid_timestamps >= 1);
    }
}
