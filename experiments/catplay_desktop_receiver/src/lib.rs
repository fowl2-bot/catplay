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
use catplay_desktop::{Admission, Frame, PcmFormat, PresentationSource, VideoQueue};
use catplay_hid::TouchScreenSingleReport;
use catplay_util::{AsyncShutdown, EventReconciler, EventSleeper};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const MAX_BYTES: usize = 2 * 1024 * 1024;
const DISPLAY_UUID: &str = "eaa2a2f5-3d46-4e51-9d87-c78bf2d86a67";
const HID_UUID: &str = "7a6b0001-10ee-44d7-bd34-6c2b3dd89d4b";

struct Audio {
    id: u64,
    format: AudioStreamBasicDescription,
    ring: Option<RingConsumer<i16>>,
    playing: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DisplayConfig {
    width: u16,
    height: u16,
    fps: u32,
}

impl Default for DisplayConfig {
    fn default() -> Self {
        Self {
            width: 800,
            height: 480,
            fps: 30,
        }
    }
}

fn hid_for_display(display: &DisplayConfig) -> HidDevice {
    HidDevice {
        uuid: HID_UUID.into(),
        display_uuid: DISPLAY_UUID.into(),
        name: "CatPlay desktop touch".into(),
        hid_descriptor: TouchScreenSingleReport::descriptor(display.width, display.height).into(),
        ..Default::default()
    }
}

struct State {
    sequence: u64,
    session: Option<u64>,
    screen: Option<u64>,
    video_generation: Option<u64>,
    handle: Option<AirPlayReceiverHandleRef>,
    hid: HidDevice,
    display: DisplayConfig,
    pending_display: Option<DisplayConfig>,
    reconnect_required: bool,
    last_touch: Option<[u8; 5]>,
    visible: bool,
    configured: bool,
    audio_visible: bool,
    origin: Instant,
    queue: VideoQueue,
    audio: Option<Audio>,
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
    fn reset_video(&mut self) {
        let generation = self.next();
        self.video_generation = Some(generation);
        self.queue.start(generation);
    }
    fn close(&mut self) {
        self.release_touch();
        self.queue.close();
        self.video_generation = None;
        self.screen = None;
        self.audio = None;
        self.handle = None;
        self.session = None;
        self.visible = false;
        self.configured = false;
        self.audio_visible = false;
        if let Some(next) = self.pending_display.take() {
            self.display = next;
            self.hid = hid_for_display(&self.display);
        }
        self.reconnect_required = false;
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
        Self::with_display_config(800, 480, 30)
    }

    pub fn with_display_config(width: u16, height: u16, fps: u32) -> Self {
        let display = DisplayConfig {
            width: width.clamp(320, 1920),
            height: height.clamp(240, 1080),
            fps: fps.clamp(1, 120),
        };
        Self(Arc::new(Mutex::new(State {
            sequence: 0,
            session: None,
            screen: None,
            video_generation: None,
            handle: None,
            hid: hid_for_display(&display),
            display,
            pending_display: None,
            reconnect_required: false,
            last_touch: None,
            visible: false,
            configured: false,
            audio_visible: false,
            origin: Instant::now(),
            queue: VideoQueue::new(4, MAX_BYTES),
            audio: None,
        })))
    }
    pub fn sink(&self) -> Receiver {
        Receiver {
            desktop: self.clone(),
            id: None,
        }
    }

    /// Update negotiated display/HID mapping. If a session is active, the new
    /// config is staged and an explicit reconnect is required before it is
    /// advertised to the controller.
    pub fn set_negotiated_display(&self, width: u16, height: u16, fps: u32) -> bool {
        let next = DisplayConfig {
            width: width.clamp(320, 1920),
            height: height.clamp(240, 1080),
            fps: fps.clamp(1, 120),
        };
        let mut s = self.0.lock().unwrap();
        if s.display == next && s.pending_display.is_none() {
            s.reconnect_required = false;
            return false;
        }
        let session_active = s.session.is_some() || s.screen.is_some() || s.handle.is_some();
        if session_active {
            s.pending_display = Some(next);
            s.reconnect_required = true;
            true
        } else {
            s.display = next.clone();
            s.hid = hid_for_display(&next);
            s.pending_display = None;
            s.reconnect_required = false;
            false
        }
    }

    pub fn reconnect_required(&self) -> bool {
        self.0.lock().unwrap().reconnect_required
    }

    pub fn negotiated_display(&self) -> (u16, u16, u32) {
        let s = self.0.lock().unwrap();
        let d = s.pending_display.as_ref().unwrap_or(&s.display);
        (d.width, d.height, d.fps)
    }

    /// Apply desktop settings that affect AirPlay negotiation. Returns true if
    /// an explicit reconnect is required before the controller sees the change.
    pub fn apply_desktop_settings(&self, settings: &catplay_desktop::settings::DesktopSettings) -> bool {
        let d = settings.negotiated_display();
        self.set_negotiated_display(d.width, d.height, u32::from(d.fps))
    }
    /// Absolute monotonic presentation deadline, plus generation-tagged packet.
    pub fn pop_video(&self) -> Option<(Instant, Frame)> {
        let mut s = self.0.lock().unwrap();
        if !s.visible || !s.configured || s.screen.is_none() {
            return None;
        }
        let frame = s.queue.pop()?;
        Some((s.origin.checked_add(Duration::from_micros(frame.pts_us))?, frame))
    }
    /// Must be checked before presenting a decoded frame, including after any
    /// resize, device-loss, decoder-restart or asynchronous presentation.
    pub fn is_current(&self, generation: u64) -> bool {
        let s = self.0.lock().unwrap();
        s.visible && s.configured && s.screen.is_some() && s.video_generation == Some(generation)
    }
    /// Report a decoder error for the active generation only.
    pub fn decoder_failed(&self, generation: u64) {
        let mut s = self.0.lock().unwrap();
        if s.visible && s.configured && s.screen.is_some() && s.video_generation == Some(generation) {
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
        let (dw, dh) = (s.display.width, s.display.height);
        if !s.visible
            || !s.configured
            || s.screen.is_none()
            || s.video_generation != Some(generation)
            || report[0] > 1
            || x > dw
            || y > dh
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
        let s = self.0.lock().unwrap();
        (s.display.width, s.display.height)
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
            width_pixels: u32::from(s.display.width),
            height_pixels: u32::from(s.display.height),
            max_fps: Some(s.display.fps),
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
        s.audio_visible = modes.main_audio.entity() == EntityEnum::Controller;
        if visible != s.visible {
            s.release_touch();
            s.visible = visible;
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
        match s.queue.push(Frame {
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
    fn configurable_display_updates_info_hid_and_reconnect() {
        use futures::executor::block_on;
        let d = Desktop::new();
        assert_eq!(d.display_size(), (800, 480));
        assert!(!d.reconnect_required());
        let changed = d.set_negotiated_display(1280, 720, 60);
        assert!(!changed, "no active session means apply immediately");
        assert_eq!(d.display_size(), (1280, 720));
        let (w, h, fps) = d.negotiated_display();
        assert_eq!((w, h, fps), (1280, 720, 60));

        let id = {
            let mut s = d.0.lock().unwrap();
            s.visible = true;
            let id = s.next();
            s.session = Some(id);
            id
        };
        let mut r = Receiver { desktop: d.clone(), id: Some(id) };
        let mut info = InfoMessageResponse::default();
        block_on(r.on_info(&mut info));
        let disp = info.displays.last().unwrap();
        assert_eq!(disp.width_pixels, 1280);
        assert_eq!(disp.height_pixels, 720);
        assert_eq!(disp.max_fps, Some(60));
        let hid = info.hid_devices.last().unwrap();
        assert!(hid.hid_descriptor.windows(2).any(|w| w == 1280u16.to_le_bytes()));
        assert!(hid.hid_descriptor.windows(2).any(|w| w == 720u16.to_le_bytes()));

        let changed = d.set_negotiated_display(1920, 1080, 60);
        assert!(changed, "active session requires explicit reconnect");
        assert!(d.reconnect_required());
        // Active display remains stable until reconnect/close.
        assert_eq!(d.display_size(), (1280, 720));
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
}
