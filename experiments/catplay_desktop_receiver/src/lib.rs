//! Transport-independent adapter of the existing CatPlay receiver traits.
//! Does not create a radio, listener, MFi device or receiver server.
//! A presentation worker must configure its decoder/audio device from these
//! contracts, and check the generation immediately before displaying a frame.

#[cfg(feature = "wifi-direct")]
pub mod wifi_direct;
pub mod split_binding;
mod split_decode;
use async_trait::async_trait;
use catplay_carplay::{
    audio::{AudioRecorderBox, AudioPlayer, AudioPlayerBox, AudioPlayerEvent, AudioStreamBasicDescription, RingConsumer},
    carplay_rx::{AirPlayReceiverHandleRef, AirPlayReceiverSink},
    modes::{AirPlayModeState, EntityEnum, SpeechMode},
    msg::{
        AudioFormat, AudioType, ControllerFeature, Display, DisplayFeature, HevcInfo, HidDevice, InfoMessageResponse,
        PrimaryInputDevice, StreamType, ViewAreaCropObservation, ViewAreaDeclaration, ViewAreaSwitchDecision,
        ViewAreaTransitionState,
    },
    rtsp_frame::{RtspError, RtspResult},
    screen::rx::{ScreenReceiverSink, ScreenReceiverSinkBox},
    video::{AnnexBConverter, AvccConfigExtended, EncodedVideoFrame, NalType},
};
use catplay_desktop::{Admission, Frame, PcmFormat, PresentationSource, SourceDiagnostics, VideoQueue, VideoQueueStats};
use catplay_desktop::audio::{AudioConverter, AudioSpec};
use catplay_desktop::split_audio::Activity;
use catplay_hid::{TouchScreenSingleReport, TouchScreenMultiReport, TouchContact, KnobReport, MediaButtonsReport};
use catplay_desktop::input::{Action, Pulse};
use catplay_desktop_mic::{MicrophoneCapture, MicrophoneConfig, MicrophoneLease, MicrophonePermission, MicrophoneSource};
use catplay_util::{AsyncShutdown, EventReconciler, EventSleeper};
use std::{
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

const MAX_BYTES: usize = catplay_desktop::settings::VIDEO_QUEUE_BYTES_STANDARD;
const MAX_FRAMES: usize = catplay_desktop::settings::DEFAULT_VIDEO_QUEUE_FRAMES as usize;
const MAX_PRESENT_FUTURE: Duration = Duration::from_millis(500);
const DISPLAY_UUID: &str = "eaa2a2f5-3d46-4e51-9d87-c78bf2d86a67";
const HID_UUID: &str = "7a6b0001-10ee-44d7-bd34-6c2b3dd89d4b";
const MULTI_HID_UUID: &str = "7a6b0004-10ee-44d7-bd34-6c2b3dd89d4b";
/// Stable desktop mixed-output format. Streams are normalized here.
const OUTPUT_RATE: u32 = 48_000;
const OUTPUT_CHANNELS: u16 = 2;
/// Bounded callback scratch. No allocations in read_pcm.
const MIX_FRAMES: usize = 512;
/// Bounded supported input rates for desktop normalization seam.
const MIN_RATE: u32 = 8_000;
const MAX_RATE: u32 = 96_000;
/// Ducking policy: when alt/navigation prompt is active alongside main/general,
/// attenuate main and keep alt at full scale with headroom. Alt alone is not
/// permanently attenuated. Activity is based on actual prompt/timeline output,
/// not only stream playing state (rtp_session emits Start once; no Pause in production).
const MAIN_DUCKED_GAIN_Q15: i32 = 16384; // -6 dB
const FULL_GAIN_Q15: i32 = 32768;
/// ~200ms at 48kHz/512-frame chunks => hold ducking briefly across prompt gaps,
/// release when alt is truly idle/silent.
const ALT_PROMPT_HOLD_CHUNKS: u32 = 19;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AudioRole {
    Main,
    Alt,
}

impl AudioRole {
    fn from_stream_type(stream: StreamType) -> Option<Self> {
        match stream {
            StreamType::GeneralAudio | StreamType::MainAudio | StreamType::MainHighAudio => Some(Self::Main),
            StreamType::AltAudio => Some(Self::Alt),
            _ => None,
        }
    }
}

#[inline]
fn scale_q15(sample: i16, gain_q15: i32) -> i32 {
    if gain_q15 == FULL_GAIN_Q15 {
        return i32::from(sample);
    }
    let prod = i32::from(sample) * gain_q15;
    // Symmetric rounding: review P2 - +16384 bias changes negative unity-adjacent samples.
    if prod >= 0 {
        (prod + 16384) / 32768
    } else {
        -((-prod + 16384) / 32768)
    }
}

#[inline]
fn saturating_mix_i16(dst: &mut [i16], src: &[i16], gain_q15: i32) {
    for (d, s) in dst.iter_mut().zip(src.iter()) {
        let v = i32::from(*d) + scale_q15(*s, gain_q15);
        *d = v.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
    }
}

/// Mode facts that qualify a stream's audio. Set from each accepted
/// `AirPlayModeState` update and cleared on ownership revocation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AudioModeEvidence {
    /// The phone_call app state is Controller-owned. Applies to either role.
    call: bool,
    /// Speech is Controller-owned and in the RecognizingSpeech mode. Applies to either role.
    recognition: bool,
    /// Turn-by-turn is Controller-owned, or speech is Controller-owned in the
    /// Speaking mode. Alt output under this evidence is a prompt.
    prompt: bool,
}

/// One stream's facts for one PCM interval. Sampled under the receiver lock.
#[derive(Clone, Copy, Debug)]
struct StreamSample {
    role: AudioRole,
    audio_type: AudioType,
    /// Playing, with a ring and valid format, and its role is visible.
    ready: bool,
    /// The stream produced real output during this interval: ring samples or
    /// non-silent converter carry.
    output: bool,
    evidence: AudioModeEvidence,
}

/// Classify one stream's effective activity. Conservative by design: any
/// output that is not explicitly prompt, media, or interactive is `Unknown`.
fn classify_stream(s: StreamSample) -> Activity {
    if !s.ready {
        return Activity::Idle;
    }
    let interactive = matches!(s.audio_type, AudioType::Telephony | AudioType::SpeechRecognition)
        || s.evidence.call
        || s.evidence.recognition;
    // Calls and recognition stay interactive even during silent gaps, on either role.
    if interactive {
        return Activity::Interactive;
    }
    if !s.output {
        return Activity::Idle;
    }
    match (s.role, s.audio_type) {
        (_, AudioType::Alert) => Activity::Prompt,
        // Alt is visible only under turn-by-turn or speech ownership. Without
        // that prompt evidence, its output is not inferred to be navigation.
        (AudioRole::Alt, _) if s.evidence.prompt => Activity::Prompt,
        (AudioRole::Main, AudioType::Media) => Activity::Media,
        _ => Activity::Unknown,
    }
}

/// Merge two stream activities into one receiver activity. `Unknown` wins
/// so an unclassified source is never silently dropped by the mixing policy.
fn combine_activity(a: Activity, b: Activity) -> Activity {
    fn rank(activity: Activity) -> u8 {
        match activity {
            Activity::Idle => 0,
            Activity::Media => 1,
            Activity::Prompt => 2,
            Activity::Interactive => 3,
            Activity::Unknown => 4,
        }
    }
    if rank(b) > rank(a) { b } else { a }
}

fn drain_ring(ring: Option<&mut RingConsumer<i16>>) {
    let Some(ring) = ring else { return; };
    // The state lock serializes consumer access. Advance only over the
    // observed timeline, including overwritten samples; never drain future
    // producer writes or spend callback time copying discarded PCM. Ring
    // producers write complete PCM frames, so this observed timeline is frame
    // aligned before it is committed.
    let readable = ring.stat().readable;
    ring.read_commit(readable);
}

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
    pub video_received: u64,
    pub video_keyframes: u64,
    pub video_nals: u64,
    pub video_bytes: u64,
    pub main_pcm_short_frames: u64,
    pub alt_pcm_short_frames: u64,
    // Audio latency / xrun instrumentation (additive, cheap).
    // Underrun events: one count per mixing callback per stream whose ring could
    // not fully supply the requested frames (empty ring, partial read, or no ring).
    // Deliberately not frame-based: pcm short frames already counts those frames.
    pub main_pcm_underrun_events: u64,
    pub alt_pcm_underrun_events: u64,
    pub main_ring_readable_samples: u64,
    pub alt_ring_readable_samples: u64,
    pub main_ring_capacity_samples: u64,
    pub alt_ring_capacity_samples: u64,
    pub main_ring_overflow_samples: u64,
    pub alt_ring_overflow_samples: u64,
    pub main_recovery_skipped_samples: u64,
    pub alt_recovery_skipped_samples: u64,
    pub pcm_lock_misses: u64,
}

type MicrophoneFactory = Arc<dyn Fn(Arc<MicrophoneLease>, Option<String>) -> AudioRecorderBox<i16> + Send + Sync>;

struct Audio {
    id: u64,
    _role: AudioRole,
    _stream_type: StreamType,
    audio_type: AudioType,
    format: AudioStreamBasicDescription,
    latency: Duration,
    ring: Option<RingConsumer<i16>>,
    playing: bool,
    converter: AudioConverter,
    #[cfg(test)]
    overflow_converter_resets: u64,
    /// Consecutive output chunks where this stream produced no real ring data.
    /// Used for prompt activity hold/release (review 175 P2). Starts at the
    /// hold limit: the hold is armed only by observed output, so a ready stream
    /// that has never produced data is not treated as a prompt.
    silent_run_chunks: u32,
    duplex_stream: Option<StreamType>,
}

impl Audio {
    fn is_ready(&self) -> bool {
        self.playing
            && self.ring.is_some()
            && self.format.channels_per_frame != 0
            && self.format.sample_rate != 0
    }

    /// Recover only after actual overflow, rather than continuously dropping
    /// samples to chase a nominal latency. Leave negotiated buffering where
    /// possible and reserve half the ring for producer bursts.
    fn recover_overflow(&mut self) -> usize {
        let channels = self.format.channels_per_frame as usize;
        if !matches!(channels, 1 | 2) {
            return 0;
        }
        let Some(ring) = self.ring.as_mut() else { return 0; };
        let st = ring.stat();
        if st.overflow == 0 {
            return 0;
        }
        let target_frames = (u128::from(self.format.sample_rate)
            * self.latency.as_millis().clamp(32, 2000)).div_ceil(1000) as usize;
        let target_frames = target_frames.min(st.capacity / channels / 2);
        let skipped = (st.readable.saturating_sub(target_frames * channels) / channels) * channels;
        if skipped != 0 {
            ring.read_commit(skipped);
            self.converter.reset();
            #[cfg(test)]
            {
                self.overflow_converter_resets += 1;
            }
        }
        skipped
    }

    fn is_prompt_active(&self) -> bool {
        self.is_ready() && self.silent_run_chunks < ALT_PROMPT_HOLD_CHUNKS
    }
}

#[derive(Clone, Debug, PartialEq)]
struct DisplayConfig {
    width: u16,
    height: u16,
    fps: u32,
    right_hand_drive: bool,
    initial_night_mode: Option<bool>,
    /// Multi-area declaration. `None` keeps the historical single-area shape.
    /// Changing it while a session is active requires an explicit reconnect.
    view_area_declaration: Option<ViewAreaDeclaration>,
}

impl Default for DisplayConfig {
    fn default() -> Self {
        Self {
            width: 800,
            height: 480,
            fps: 30,
            right_hand_drive: false,
            initial_night_mode: None,
            view_area_declaration: None,
        }
    }
}

fn hid_for_display(display: &DisplayConfig, multi: bool) -> HidDevice {
    HidDevice {
        uuid: if multi { MULTI_HID_UUID } else { HID_UUID }.into(),
        display_uuid: DISPLAY_UUID.into(),
        name: "CatPlay desktop touch".into(),
        hid_descriptor: if multi {
            TouchScreenMultiReport::descriptor(display.width, display.height).to_vec().into()
        } else {
            TouchScreenSingleReport::descriptor(display.width, display.height).into()
        },
        ..Default::default()
    }
}

/// Convert a declared view area into the committed touch-map rectangle.
/// Negative or oversized values are refused (iOS would tear the session down
/// for odd/invalid geometry anyway).
fn view_rect_from_area(area: &catplay_carplay::msg::ViewArea) -> Option<catplay_desktop::ViewRect> {
    Some(catplay_desktop::ViewRect {
        x: u16::try_from(area.origin_x_pixels).ok()?,
        y: u16::try_from(area.origin_y_pixels).ok()?,
        width: u16::try_from(area.width_pixels).ok()?,
        height: u16::try_from(area.height_pixels).ok()?,
    })
}

fn control_devices() -> [HidDevice; 2] {
    [
        HidDevice {
            uuid: "7a6b0002-10ee-44d7-bd34-6c2b3dd89d4b".into(),
            display_uuid: DISPLAY_UUID.into(),
            name: "CatPlay desktop knob".into(),
            hid_descriptor: KnobReport::descriptor().into(),
            ..Default::default()
        },
        HidDevice {
            uuid: "7a6b0003-10ee-44d7-bd34-6c2b3dd89d4b".into(),
            display_uuid: DISPLAY_UUID.into(),
            name: "CatPlay desktop media".into(),
            hid_descriptor: MediaButtonsReport::descriptor().into(),
            ..Default::default()
        },
    ]
}

#[derive(Clone, Copy)]
enum LastTouch {
    Single([u8; 5]),
    Multi([u8; 12]),
}

/// Split focus is additional to explicit capture consent. An unmanaged
/// receiver retains the historical single-source behavior.
#[derive(Default)]
enum SplitMicFocus {
    #[default]
    Unmanaged,
    Detached,
    Bound(Option<catplay_desktop::split::Grant>),
}

/// Speaker focus is independent of microphone focus and of receiver-local
/// protocol audio ownership. `Unmanaged` preserves the single-source path.
#[derive(Default)]
enum SplitAudioFocus {
    #[default]
    Unmanaged,
    Detached,
    Bound(Option<catplay_desktop::split::Grant>),
}

struct State {
    sequence: u64,
    ownership_epoch: u64,
    session: Option<u64>,
    screen: Option<u64>,
    video_generation: Option<u64>,
    handle: Option<AirPlayReceiverHandleRef>,
    hid: HidDevice,
    display: DisplayConfig,
    pending_display: Option<DisplayConfig>,
    lab_advertised: Option<catplay_desktop::lab::Advertised>,
    lab_protocol: Option<Arc<catplay_desktop::lab::ProtocolDetails>>,
    lab_input_caps: catplay_desktop::lab::InputCapabilities,
    lab_knob: Option<HidDevice>,
    lab_media: Option<HidDevice>,
    lab_events: std::collections::VecDeque<catplay_desktop::lab::ProtocolEvent>,
    lab_started: Instant,
    lab_sequence: u64,
    reconnect_required: bool,
    /// Runtime view-area switch state; `None` when no multi-area declaration
    /// is active (historical single-area behavior).
    view_area: Option<ViewAreaTransitionState>,
    /// Committed in-band crop used for touch mapping. Never changes on an
    /// unconfirmed or unmanaged crop.
    active_view_rect: Option<catplay_desktop::ViewRect>,
    pending_queue_limits: Option<(usize, usize)>,
    last_touch: Option<LastTouch>,
    // Capability is published by the actual presentation decoder, not an
    // assumption based on GPU model. Snapshot on session admission.
    hevc_decoder_ready: bool,
    hevc_session_ready: bool,
    hevc_negotiated: bool,
    multi_requested: bool,
    capture_ready: bool,
    info_sent: bool,
    multi_advertised: bool,
    visible: bool,
    configured: bool,
    main_audio_visible: bool,
    /// Receiver-local mirror of an external speaker grant; NOT a protocol change.
    /// Defaults to `true` for existing single-source output; split-screen
    /// adapters can explicitly revoke/regrant output without touching pairing.
    speaker_output_owned: bool,
    alt_audio_visible: bool,
    /// Mode facts used to classify PCM activity returned with each read.
    audio_mode: AudioModeEvidence,
    origin: Instant,
    queue: VideoQueue,
    /// At most one main/general and one alt/navigation stream.
    main_audio: Option<Audio>,
    alt_audio: Option<Audio>,
    /// Stable mixed output id exposed through PresentationSource. Rotated on
    /// session boundaries so stale callbacks cannot consume replacement-session PCM.
    output_audio_id: u64,
    telemetry: DesktopTelemetry,
    microphone_factory: Option<MicrophoneFactory>,
    split_mic_focus: SplitMicFocus,
    split_audio_focus: SplitAudioFocus,
    microphone_device: Option<String>,
    microphone_reconnect_required: bool,
    microphone: Weak<MicrophoneLease>,
    /// Atomic playback validity epoch, bumped on every audio ownership change.
    audio_epoch: Arc<std::sync::atomic::AtomicU64>,
}

impl State {
    fn lab_event(&mut self, kind: &'static str) {
        self.lab_sequence = self.lab_sequence.saturating_add(1);
        if self.lab_events.len() == 64 { self.lab_events.pop_front(); }
        self.lab_events.push_back(catplay_desktop::lab::ProtocolEvent {
            sequence: self.lab_sequence,
            elapsed_ms: self.lab_started.elapsed().as_millis().min(u64::MAX as u128) as u64,
            kind,
        });
    }

    /// Bump atomic playback validity epoch on any audio ownership change.
    fn bump_audio_epoch(&self) {
        self.audio_epoch.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }
    fn next(&mut self) -> u64 {
        self.sequence = self
            .sequence
            .checked_add(1)
            .expect("desktop generation exhausted");
        self.sequence
    }
    fn release_touch(&mut self) {
        let Some(mut report) = self.last_touch.take() else { return; };
        let Some(handle) = self.handle.as_ref() else { return; };
        match &mut report {
            LastTouch::Single(bytes) => {
                bytes[0] = 0;
                handle.send_hid_report(Instant::now(), &self.hid, bytes);
            }
            LastTouch::Multi(bytes) => {
                bytes[1] = 0;
                bytes[7] = 0;
                handle.send_hid_report(Instant::now(), &self.hid, bytes);
            }
        }
    }
    fn bump_epoch(&mut self) {
        self.revoke_split_mic_focus();
        self.revoke_split_audio_focus();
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
        self.revoke_split_mic_focus();
        self.revoke_split_audio_focus();
        self.release_touch();
        let generation = self.next();
        self.video_generation = Some(generation);
        self.queue.start(generation);
        self.telemetry.generation_changes += 1;
        self.active_view_rect = None;
        if let Some(view_area) = self.view_area.as_mut() {
            view_area.set_generation(generation);
        }
    }

    /// Keep the runtime switch state in sync with the (gated) declaration.
    /// An invalid declaration fails closed to single-area behavior.
    fn sync_view_area_declaration(&mut self, gate_enabled: bool) {
        let declaration = gate_enabled
            .then(|| self.display.view_area_declaration.clone())
            .flatten();
        match declaration {
            Some(declaration) => {
                if self
                    .view_area
                    .as_ref()
                    .is_none_or(|state| state.declaration() != &declaration)
                {
                    self.view_area = ViewAreaTransitionState::new(DISPLAY_UUID, declaration).ok();
                    self.active_view_rect = None;
                }
            }
            None => {
                self.view_area = None;
                self.active_view_rect = None;
            }
        }
    }

    /// Feed the in-band screen-stream crop. A crop-only `VideoConfig` is not a
    /// new video epoch, so this never resets the decoder or touch.
    fn observe_view_area_crop(&mut self, rect: Option<catplay_carplay::video::VideoViewRect>) {
        let (Some(view_area), Some(generation), Some(rect)) =
            (self.view_area.as_mut(), self.video_generation, rect)
        else {
            return;
        };
        match view_area.observe_crop(rect, generation) {
            ViewAreaCropObservation::Committed(index)
            | ViewAreaCropObservation::TransitionCommitted(index) => {
                self.active_view_rect =
                    view_rect_from_area(&view_area.declaration().view_areas[index as usize]);
            }
            ViewAreaCropObservation::Unmanaged
            | ViewAreaCropObservation::Unchanged
            | ViewAreaCropObservation::StaleGeneration => {}
        }
    }

    /// Answer an explicit request immediately; an invalid index is refused
    /// rather than passed through (iOS would silently clamp it to 0).
    fn request_view_area_now(&mut self, target: u64) -> Option<catplay_carplay::msg::CommandUpdateViewArea> {
        match self.view_area.as_mut()?.request_now(target) {
            ViewAreaSwitchDecision::Send(command) => Some(command),
            ViewAreaSwitchDecision::Deferred | ViewAreaSwitchDecision::Rejected(_) => None,
        }
    }
    fn revoke_split_mic_focus(&mut self) {
        if let SplitMicFocus::Bound(grant) = &mut self.split_mic_focus {
            *grant = None;
            self.revoke_microphone();
        }
    }

    fn microphone_focus_allows_capture(&self) -> bool {
        match &self.split_mic_focus {
            SplitMicFocus::Unmanaged => true,
            SplitMicFocus::Detached => false,
            SplitMicFocus::Bound(grant) => grant.is_some_and(|g| {
                g.channel == catplay_desktop::split::Channel::Mic
                    && self.visible && self.configured && self.screen.is_some()
                    && self.session.is_some()
                    && self.video_generation == Some(g.session.generation)
            }),
        }
    }

    /// Speaker focus is an additional explicit grant, never inferred from
    /// touch, keyboard, microphone focus, or protocol audio ownership.
    fn speaker_focus_allows_output(&self) -> bool {
        match &self.split_audio_focus {
            SplitAudioFocus::Unmanaged => true,
            SplitAudioFocus::Detached => false,
            SplitAudioFocus::Bound(grant) => grant.is_some_and(|g| {
                g.channel == catplay_desktop::split::Channel::Audio
                    && self.visible && self.configured && self.screen.is_some()
                    && self.session.is_some()
                    && self.video_generation == Some(g.session.generation)
            }),
        }
    }

    fn speaker_output_allowed(&self) -> bool {
        self.speaker_output_owned && self.speaker_focus_allows_output()
    }

    /// Drop queued output and converter carry for both receiver-local streams.
    /// The epoch bump fences callbacks which already started with older tags.
    fn purge_speaker_output(&mut self) {
        self.bump_audio_epoch();
        if let Some(a) = self.main_audio.as_mut() {
            a.converter.reset();
            drain_ring(a.ring.as_mut());
        }
        if let Some(a) = self.alt_audio.as_mut() {
            a.converter.reset();
            drain_ring(a.ring.as_mut());
        }
    }

    fn revoke_split_audio_focus(&mut self) {
        if let SplitAudioFocus::Bound(grant) = &mut self.split_audio_focus {
            if grant.take().is_some() {
                self.purge_speaker_output();
            }
        }
    }

    /// Install one explicit speaker grant. The caller has already revoked every
    /// old grant. Returns whether output is allowed with the new grant.
    fn bind_split_audio_grant(&mut self, grant: catplay_desktop::split::Grant) -> bool {
        if !matches!(self.split_audio_focus, SplitAudioFocus::Bound(_)) {
            return false;
        }
        self.split_audio_focus = SplitAudioFocus::Bound(Some(grant));
        // Every grant transition starts from an empty ring/converter so an
        // earlier owner's pending output can never be replayed.
        self.purge_speaker_output();
        self.speaker_output_allowed()
    }

    fn revoke_microphone(&mut self) {
        if let Some(lease) = self.microphone.upgrade() {
            lease.revoke();
            self.lab_event("Microphone lease revoked");
            eprintln!("MIC_LEASE revoked session={:?}", self.session);
        }
        self.microphone = Weak::new();
    }
    fn revoke_ownership(&mut self) {
        if self.session.is_some() { self.lab_event("Session closed"); }
        self.lab_advertised = None;
        self.lab_protocol = None;
        self.lab_input_caps = Default::default();
        self.lab_knob = None;
        self.lab_media = None;
        self.revoke_microphone();
        self.release_touch();
        self.queue.close();
        self.video_generation = None;
        self.screen = None;
        self.bump_ownership();
        self.main_audio = None;
        self.alt_audio = None;
        self.bump_audio_epoch();
        self.handle = None;
        self.session = None;
        self.microphone_reconnect_required = false;
        self.view_area = None;
        self.active_view_rect = None;
        self.visible = false;
        self.configured = false;
        self.main_audio_visible = false;
        self.alt_audio_visible = false;
        self.audio_mode = AudioModeEvidence::default();
        // Session boundary: rotate output id so stale callbacks cannot consume
        // replacement-session PCM and presentation sees boundary.
        self.output_audio_id = self.next();
        if let Some(next) = self.pending_display.take() {
            self.display = next;
        }
        self.info_sent = false;
        self.multi_advertised = false;
        self.hevc_session_ready = false;
        self.hevc_negotiated = false;
        self.hid = hid_for_display(&self.display, false);
        self.reconnect_required = false;
        self.apply_pending_queue_limits();
    }
    fn apply_pending_queue_limits(&mut self) {
        if let Some((max_frames, max_bytes)) = self.pending_queue_limits.take() {
            let _ = self.queue.reconfigure_limits(max_frames, max_bytes);
        }
    }
    fn close(&mut self) {
        self.revoke_ownership();
    }
    fn audio_slot(&self, role: AudioRole) -> &Option<Audio> {
        match role {
            AudioRole::Main => &self.main_audio,
            AudioRole::Alt => &self.alt_audio,
        }
    }
    fn audio_slot_mut(&mut self, role: AudioRole) -> &mut Option<Audio> {
        match role {
            AudioRole::Main => &mut self.main_audio,
            AudioRole::Alt => &mut self.alt_audio,
        }
    }
    fn has_any_audio(&self) -> bool {
        self.main_audio.as_ref().is_some_and(|a| a.ring.is_some())
            || self.alt_audio.as_ref().is_some_and(|a| a.ring.is_some())
    }
    fn telemetry_snapshot(&self) -> DesktopTelemetry {
        let mut t = self.telemetry;
        t.queue = self.queue.stats();
        let push_invalid_timestamps = t.invalid_timestamps;
        t.invalid_timestamps = push_invalid_timestamps
            .saturating_add(t.queue.invalid_timestamps);
        t
    }
}

#[derive(Clone)]
pub struct Desktop(Arc<Mutex<State>>, Arc<std::sync::atomic::AtomicU64>, Arc<std::sync::atomic::AtomicU64>);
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
            right_hand_drive: false,
            initial_night_mode: None,
            view_area_declaration: None,
        };
        let epoch = Arc::new(std::sync::atomic::AtomicU64::new(1));
        Self(Arc::new(Mutex::new(State {
            sequence: 0,
            ownership_epoch: 0,
            session: None,
            screen: None,
            video_generation: None,
            handle: None,
            hid: hid_for_display(&display, false),
            display,
            pending_display: None,
            lab_advertised: None,
            lab_protocol: None,
            lab_input_caps: Default::default(),
            lab_knob: None,
            lab_media: None,
            lab_events: std::collections::VecDeque::with_capacity(64),
            lab_started: Instant::now(),
            lab_sequence: 0,
            reconnect_required: false,
            view_area: None,
            active_view_rect: None,
            pending_queue_limits: None,
            last_touch: None,
            hevc_decoder_ready: false,
            hevc_session_ready: false,
            hevc_negotiated: false,
            multi_requested: false,
            capture_ready: false,
            info_sent: false,
            multi_advertised: false,
            visible: false,
            configured: false,
            main_audio_visible: false,
            speaker_output_owned: true,
            alt_audio_visible: false,
            audio_mode: AudioModeEvidence::default(),
            origin: Instant::now(),
            queue: VideoQueue::new(MAX_FRAMES, MAX_BYTES),
            main_audio: None,
            alt_audio: None,
            output_audio_id: 1,
            telemetry: DesktopTelemetry::default(),
            microphone_factory: None,
            split_mic_focus: SplitMicFocus::default(),
            split_audio_focus: SplitAudioFocus::default(),
            microphone_device: None,
            microphone_reconnect_required: false,
            microphone: Weak::new(),
            audio_epoch: epoch.clone(),
        })), epoch, Arc::new(std::sync::atomic::AtomicU64::new(0)))
    }

    /// Construct a live desktop from launcher settings. `microphone_opt_in`
    /// must reflect explicit operator consent (e.g. --microphone). Constructing
    /// the factory does not open an input device; negotiated stream ownership
    /// and recorder Start still gate actual capture.
    pub fn from_launch_settings(settings: &catplay_desktop::settings::DesktopSettings, microphone_opt_in: bool) -> Result<Self, &'static str> {
        let display = settings.negotiated_display();
        let desktop = Self::with_display_config(display.width, display.height, u32::from(display.fps));
        {
            let mut s = desktop.0.lock().unwrap();
            s.display.right_hand_drive = settings.right_hand_drive;
            s.display.initial_night_mode = settings.initial_night_mode;
            let _ = s.queue.reconfigure_limits(
                settings.effective_video_queue_frames(),
                settings.video_queue_bytes(),
            );
        }
        desktop.set_microphone_device(settings.microphone_device.as_deref());
        if microphone_opt_in {
            desktop.set_microphone_enabled(true)?;
        }
        Ok(desktop)
    }

    /// Set independent externally-owned speaker output permission.
    ///
    /// Receiver protocol `main_audio_visible`, `alt_audio_visible`, output id,
    /// pairing/session state, and microphone ownership are unchanged. Stream
    /// eligibility itself is preserved; revocation/regrant bumps audio epochs,
    /// resets main + alt converters, discards queued main + alt output, and
    /// lets `AudioController` cancel stale output + flush it on its next poll.
    /// Output produces silence whenever permission is absent.
    pub fn set_speaker_output_owned(&self, owned: bool) {
        let mut s = self.0.lock().unwrap();
        if s.speaker_output_owned == owned { return; }
        s.speaker_output_owned = owned;
        s.purge_speaker_output();
    }

    /// Explicit experimental opt-in. Mode is frozen on the first /info response
    /// of each session; changing this request cannot change its HID format.
    pub fn request_multitouch(&self, enabled: bool) {
        self.0.lock().unwrap().multi_requested = enabled;
    }

    /// Explicit user action, not persisted. Turning capture off revokes the
    /// current lease immediately; enabling never opens the input device.
    pub fn set_microphone_enabled(&self, enabled: bool) -> Result<(), &'static str> {
        let mut s = self.0.lock().unwrap();
        if !enabled {
            s.revoke_split_mic_focus();
            s.revoke_microphone();
            s.microphone_factory = None;
            eprintln!("MIC_PERMISSION enabled=false");
            return Ok(());
        }
        #[cfg(feature = "cpal-capture")]
        {
            if s.microphone_factory.is_none() {
                s.microphone_factory = Some(Arc::new(|lease, device| {
                    let config = MicrophoneConfig {
                        device: device.map_or(Default::default(), catplay_desktop_mic::MicrophoneDevice::Named),
                        // Source format is device-dependent; CpalMicrophoneSource
                        // wires the NativeConverter/AudioConverter resampler seam
                        // when the selected device format differs from negotiated.
                        converter: None,
                    };
                    let source = catplay_desktop_mic::CpalMicrophoneSource::new(config.clone());
                    Box::new(MicrophoneCapture::new(MicrophonePermission::grant_user_consent(), config, source).with_lease(lease))
                }));
            }
            eprintln!("MIC_PERMISSION enabled=true");
            Ok(())
        }
        #[cfg(not(feature = "cpal-capture"))]
        Err("microphone capture unavailable in this build")
    }

    /// An endpoint change fences the old recorder and takes effect after reconnect.
    pub fn set_microphone_device(&self, device: Option<&str>) -> bool {
        let mut s = self.0.lock().unwrap();
        if s.microphone_device.as_deref() == device {
            return false;
        }
        s.revoke_split_mic_focus();
        s.revoke_microphone();
        s.microphone_device = device.map(str::to_owned);
        if s.session.is_some() && s.microphone_factory.is_some() {
            s.microphone_reconnect_required = true;
        }
        s.microphone_reconnect_required && s.microphone_factory.is_some()
    }

    pub fn microphone_enabled(&self) -> bool {
        self.0.lock().unwrap().microphone_factory.is_some()
    }

    pub fn telemetry(&self) -> DesktopTelemetry {
        self.0.lock().unwrap().telemetry_snapshot()
    }
    /// Explicitly opt in to microphone capture. The factory must create a
    /// fresh source and converter per negotiated stream; it must not open
    /// devices itself (MicrophoneSource::start owns device startup).
    pub fn with_microphone_source<S, F>(permission: MicrophonePermission, factory: F) -> Self
    where
        S: MicrophoneSource,
        F: Fn() -> (MicrophoneConfig, S) + Send + Sync + 'static,
    {
        let desktop = Self::new();
        desktop.0.lock().unwrap().microphone_factory = Some(Arc::new(move |lease, _device| {
            let (config, source) = factory();
            Box::new(MicrophoneCapture::new(permission, config, source).with_lease(lease))
        }));
        desktop
    }

    #[cfg(feature = "cpal-capture")]
    pub fn with_cpal_microphone<F>(permission: MicrophonePermission, config: F) -> Self
    where
        F: Fn() -> MicrophoneConfig + Send + Sync + 'static,
    {
        Self::with_microphone_source(permission, move || {
            let config = config();
            let source = catplay_desktop_mic::CpalMicrophoneSource::new(config.clone());
            (config, source)
        })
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
        let mut s = self.0.lock().unwrap();
        let current = s.pending_display.as_ref().unwrap_or(&s.display);
        let (right_hand_drive, initial_night_mode) = (current.right_hand_drive, current.initial_night_mode);
        Self::stage_display(&mut s, width, height, fps, right_hand_drive, initial_night_mode)
    }

    fn stage_display(s: &mut State, width: u16, height: u16, fps: u32, right_hand_drive: bool, initial_night_mode: Option<bool>) -> bool {
        let view_area_declaration = s
            .pending_display
            .as_ref()
            .unwrap_or(&s.display)
            .view_area_declaration
            .clone();
        let next = DisplayConfig {
            width: width.clamp(320, 1920),
            height: height.clamp(240, 1080),
            fps: fps.clamp(1, 120),
            right_hand_drive,
            initial_night_mode,
            view_area_declaration,
        };
        if s.display == next {
            s.pending_display = None;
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
            s.hid = hid_for_display(&next, false);
            s.pending_display = None;
            s.reconnect_required = false;
            false
        }
    }

    pub fn reconnect_required(&self) -> bool {
        self.0.lock().unwrap().reconnect_required
    }

    /// Stage or apply a multi-area view declaration.
    ///
    /// The declared set is negotiated in `/info`, so changing it during an
    /// active session cannot take effect in-session: it is staged and returns
    /// `true` until the caller reconnects. Selecting among already-declared
    /// areas never needs a reconnect.
    pub fn set_view_area_declaration(&self, declaration: Option<ViewAreaDeclaration>) -> bool {
        let mut s = self.0.lock().unwrap();
        let mut current = s.pending_display.clone().unwrap_or_else(|| s.display.clone());
        if current.view_area_declaration == declaration {
            return s.reconnect_required;
        }
        current.view_area_declaration = declaration;
        let session_active = s.session.is_some() || s.screen.is_some() || s.handle.is_some();
        if session_active {
            s.pending_display = Some(current);
            s.reconnect_required = true;
            true
        } else {
            s.display = current;
            s.pending_display = None;
            s.reconnect_required = false;
            false
        }
    }

    /// Answer an explicit view-area request now. Returns the validated command
    /// for the receiver to send, or `None` when the request is refused or
    /// duplicates an in-flight switch.
    pub fn request_view_area(&self, index: u64) -> Option<catplay_carplay::msg::CommandUpdateViewArea> {
        self.0.lock().unwrap().request_view_area_now(index)
    }

    /// Committed in-band crop for touch mapping, if the phone has confirmed a
    /// declared view area.
    pub fn active_view_rect(&self) -> Option<catplay_desktop::ViewRect> {
        self.0.lock().unwrap().active_view_rect
    }

    pub fn negotiated_display(&self) -> (u16, u16, u32) {
        let s = self.0.lock().unwrap();
        let d = s.pending_display.as_ref().unwrap_or(&s.display);
        (d.width, d.height, d.fps)
    }

    pub fn video_queue_limits(&self) -> (usize, usize) {
        let s = self.0.lock().unwrap();
        s.pending_queue_limits
            .unwrap_or((s.queue.max_frames(), s.queue.max_bytes()))
    }

    /// Apply desktop settings that affect AirPlay negotiation. Returns true if
    /// an explicit reconnect is required before the controller sees the change.
    pub fn apply_desktop_settings(&self, settings: &catplay_desktop::settings::DesktopSettings) -> bool {
        let max_frames = settings.effective_video_queue_frames();
        let max_bytes = settings.video_queue_bytes();
        {
            let mut s = self.0.lock().unwrap();
            if s.screen.is_some() {
                // Keep the negotiated stream's byte limit until it closes: rejecting
                // an AU against a newly lowered setting would terminate the TCP loop.
                s.pending_queue_limits = Some((max_frames, max_bytes));
            } else {
                let _ = s.queue.reconfigure_limits(max_frames, max_bytes);
                s.pending_queue_limits = None;
            }
        }
        let d = settings.negotiated_display();
        Self::stage_display(&mut self.0.lock().unwrap(), d.width, d.height, u32::from(d.fps), settings.right_hand_drive, settings.initial_night_mode)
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
    /// True while CarPlay projection is actively owned and configured.
    pub fn is_projection_active(&self) -> bool {
        let s = self.0.lock().unwrap();
        s.visible && s.configured && s.screen.is_some() && s.session.is_some()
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
        if s.multi_advertised {
            // Mouse fallback uses slot zero in the already-advertised format.
            let bytes = TouchScreenMultiReport([
                TouchContact { down: report[0] == 1, x, y },
                TouchContact::default(),
            ]).to_bytes();
            handle.send_hid_report(Instant::now(), &s.hid, &bytes);
            s.last_touch = (report[0] == 1).then_some(LastTouch::Multi(bytes));
        } else {
            handle.send_hid_report(Instant::now(), &s.hid, &report);
            s.last_touch = (report[0] == 1).then_some(LastTouch::Single(report));
        }
        true
    }
    /// Send a complete discrete control pulse while holding the same session
    /// lock used by touch; neither half can target a replacement session.
    pub fn send_control(&self, generation: u64, action: Action) -> bool {
        let trace = catplay_desktop::diagnostics::controls();
        let s = self.0.lock().unwrap();
        if !s.visible || !s.configured || s.screen.is_none() || s.session.is_none()
            || s.video_generation != Some(generation) {
            if trace {
                eprintln!("control_trace: receiver rejected visible={} configured={} screen={} session={} generation_matches={}", s.visible, s.configured, s.screen.is_some(), s.session.is_some(), s.video_generation == Some(generation));
            }
            return false;
        }
        let Some(handle) = s.handle.as_ref() else {
            if trace { eprintln!("control_trace: receiver rejected missing handle"); }
            return false;
        };
        let [knob, media] = control_devices();
        let pulse = action.pulse();
        let (device, press, release): (&HidDevice, &[u8], &[u8]) = match &pulse {
            Pulse::Knob(a, b) => (&knob, a, b),
            Pulse::Media(a, b) => (&media, a, b),
        };
        let now = Instant::now();
        handle.send_hid_report(now, device, press);
        handle.send_hid_report(now, device, release);
        if trace {
            eprintln!("control_trace: receiver dispatched device={} press={press:02x?} release={release:02x?} (remote acknowledgement unknown)", device.name);
        }
        true
    }

    pub fn send_multitouch(&self, generation: u64, report: [u8; 12]) -> bool {
        let mut s = self.0.lock().unwrap();
        if !s.visible || !s.configured || s.screen.is_none()
            || s.video_generation != Some(generation)
            || !s.multi_advertised || !s.capture_ready
            || !valid_multi_report(&report, s.display.width, s.display.height)
        {
            return false;
        }
        let Some(handle) = s.handle.as_ref() else { return false; };
        handle.send_hid_report(Instant::now(), &s.hid, &report);
        s.last_touch = (report[1] != 0 || report[7] != 0).then_some(LastTouch::Multi(report));
        true
    }

    /// Stable mixed output format. A single active or negotiated main/alt stream
    /// is normalized to this output; multiple streams are mixed into it.
    pub fn audio_format(&self) -> Option<(u64, AudioStreamBasicDescription)> {
        let s = self.0.lock().unwrap();
        if !s.has_any_audio() {
            return None;
        }
        Some((s.output_audio_id, AudioStreamBasicDescription::fill_pcm(OUTPUT_RATE, 16, 16, OUTPUT_CHANNELS as u8, false)))
    }
    /// Nonblocking callback. Mixes active main/general and alt/navigation
    /// streams into a stable output format. Ring timelines preserve source
    /// timing; contention or stop gives silence without consuming a different
    /// stream. No allocations or network I/O.
    pub fn read_pcm(&self, id: u64, out: &mut [i16]) {
        self.read_pcm_epoch_locked(id, self.1.load(std::sync::atomic::Ordering::Acquire), out);
    }
    /// Epoch-tagged, lock-atomic read: `epoch` is validated under the SAME
    /// state lock that consumes the rings, so revoke/reacquire between a
    /// caller's precheck and this read cannot drain replacement PCM.
    /// Returns whether samples were consumed from exactly `epoch`;
    /// `false` (including lock contention) leaves `out` silent and consumes nothing.
    fn read_pcm_epoch_locked(&self, id: u64, epoch: u64, out: &mut [i16]) -> bool {
        self.read_pcm_epoch_activity(id, epoch, out).is_some()
    }
    /// Epoch-tagged read that also reports the receiver activity of the same
    /// PCM interval. Activity is sampled under the same lock that consumes the
    /// rings, so it describes exactly the audio returned.
    ///
    /// Returns `None` when the read is refused: wrong output id, denied
    /// speaker output, stale `epoch`, bad geometry, or lock contention. A
    /// refused read leaves `out` silent and consumes nothing. Returns
    /// `Some(Idle)` for a successful read with nothing playing.
    pub fn read_pcm_epoch_activity(&self, id: u64, epoch: u64, out: &mut [i16]) -> Option<Activity> {
        out.fill(0);
        let Ok(mut s) = self.0.try_lock() else {
            self.2.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return None;
        };
        if s.output_audio_id != id
            || !s.speaker_output_allowed()
            || s.audio_epoch.load(std::sync::atomic::Ordering::Acquire) != epoch
        {
            return None;
        }
        let dc = OUTPUT_CHANNELS as usize;
        if dc == 0 || out.len() % dc != 0 {
            return None;
        }
        let total_frames = out.len() / dc;
        let mut offset_frames = 0usize;
        let mut main_output = false;
        let mut alt_output = false;
        let mut main_short = 0u64;
        let mut alt_short = 0u64;
        let mut main_underrun = 0u64; // underrun events, not frames (see Telemetry docs)
        let mut alt_underrun = 0u64;
        let mut main_recovery_skipped = 0u64;
        let mut alt_recovery_skipped = 0u64;
        while offset_frames < total_frames {
            let chunk_frames = (total_frames - offset_frames).min(MIX_FRAMES);
            let out_chunk = &mut out[offset_frames * dc..(offset_frames + chunk_frames) * dc];

            // Process Alt first so prompt activity is known before mixing Main.
            let mut alt_active = s.alt_audio_visible
                && s.alt_audio
                    .as_ref()
                    .is_some_and(|a| a.is_prompt_active());
            if s.alt_audio_visible {
                if let Some(a) = s.alt_audio.as_mut() {
                    if a.is_ready() {
                        let sc = a.format.channels_per_frame as usize;
                        if sc > 0 && sc <= 2 {
                            alt_recovery_skipped += a.recover_overflow() as u64;
                            let want_src = a
                                .converter
                                .needed_new_frames_for(chunk_frames)
                                .min(a.converter.input_scratch_capacity_frames());
                            let mut got_ring_samples = 0usize;
                            let mut src_n = 0usize;
                            if want_src > 0 {
                                let scratch = a.converter.input_scratch_mut(want_src);
                                src_n = scratch.len() / sc;
                                if let Some(ring) = a.ring.as_mut() {
                                    let readable = ring.stat().readable;
                                    if readable == 0 {
                                        // No data: do not advance ring timeline (avoids stuck-ahead on idle).
                                        scratch.fill(0);
                                        got_ring_samples = 0;
                                        alt_underrun += 1;
                                    } else {
                                        got_ring_samples = match ring.read(scratch) {
                                            Ok(()) => scratch.len(),
                                            Err(r) => {
                                                if r.underflow > 0 {
                                                    alt_underrun += 1;
                                                }
                                                r.copied
                                            }
                                        };
                                    }
                                } else {
                                    scratch.fill(0);
                                    alt_underrun += 1;
                                }
                            }
                            let short = src_n.saturating_sub(got_ring_samples / sc) as u64;
                            alt_short += short;
                            if want_src == 0 {
                            } else if got_ring_samples > 0 {
                                a.silent_run_chunks = 0;
                                alt_output = true;
                            } else {
                                a.silent_run_chunks = a.silent_run_chunks.saturating_add(1);
                            }
                            alt_active = a.is_prompt_active();
                            let mut conv = [0i16; MIX_FRAMES * OUTPUT_CHANNELS as usize];
                            let conv_out = &mut conv[..chunk_frames * dc];
                            let (_accepted, produced) =
                                a.converter.convert_from_scratch(src_n, conv_out);
                            if produced < chunk_frames {
                                for v in &mut conv_out[produced * dc..chunk_frames * dc] {
                                    *v = 0;
                                }
                            }
                            // Converter carry can emit non-silent PCM with no ring read.
                            if conv_out.iter().any(|&v| v != 0) {
                                alt_output = true;
                            }
                            saturating_mix_i16(out_chunk, &conv_out[..chunk_frames * dc], FULL_GAIN_Q15);
                        }
                    }
                }
            }

            let main_gain = if alt_active { MAIN_DUCKED_GAIN_Q15 } else { FULL_GAIN_Q15 };
            if s.main_audio_visible {
                if let Some(a) = s.main_audio.as_mut() {
                    if a.is_ready() {
                        let sc = a.format.channels_per_frame as usize;
                        if sc > 0 && sc <= 2 {
                            main_recovery_skipped += a.recover_overflow() as u64;
                            let want_src = a
                                .converter
                                .needed_new_frames_for(chunk_frames)
                                .min(a.converter.input_scratch_capacity_frames());
                            let mut got_ring_samples = 0usize;
                            let mut src_n = 0usize;
                            if want_src > 0 {
                                let scratch = a.converter.input_scratch_mut(want_src);
                                src_n = scratch.len() / sc;
                                if let Some(ring) = a.ring.as_mut() {
                                    let readable = ring.stat().readable;
                                    if readable == 0 {
                                        scratch.fill(0);
                                        got_ring_samples = 0;
                                        main_underrun += 1;
                                    } else {
                                        got_ring_samples = match ring.read(scratch) {
                                            Ok(()) => scratch.len(),
                                            Err(r) => {
                                                if r.underflow > 0 {
                                                    main_underrun += 1;
                                                }
                                                r.copied
                                            }
                                        };
                                    }
                                } else {
                                    scratch.fill(0);
                                    main_underrun += 1;
                                }
                            }
                            let short = src_n.saturating_sub(got_ring_samples / sc) as u64;
                            main_short += short;
                            if want_src == 0 {
                            } else if got_ring_samples > 0 {
                                a.silent_run_chunks = 0;
                                main_output = true;
                            } else {
                                a.silent_run_chunks = a.silent_run_chunks.saturating_add(1);
                            }
                            let mut conv = [0i16; MIX_FRAMES * OUTPUT_CHANNELS as usize];
                            let conv_out = &mut conv[..chunk_frames * dc];
                            let (_accepted, produced) =
                                a.converter.convert_from_scratch(src_n, conv_out);
                            if produced < chunk_frames {
                                for v in &mut conv_out[produced * dc..chunk_frames * dc] {
                                    *v = 0;
                                }
                            }
                            // Converter carry can emit non-silent PCM with no ring read.
                            if conv_out.iter().any(|&v| v != 0) {
                                main_output = true;
                            }
                            saturating_mix_i16(out_chunk, &conv_out[..chunk_frames * dc], main_gain);
                        }
                    }
                }
            }

            offset_frames += chunk_frames;
        }
        s.telemetry.main_pcm_short_frames = s.telemetry.main_pcm_short_frames.saturating_add(main_short);
        s.telemetry.alt_pcm_short_frames = s.telemetry.alt_pcm_short_frames.saturating_add(alt_short);
        s.telemetry.main_pcm_underrun_events = s.telemetry.main_pcm_underrun_events.saturating_add(main_underrun);
        s.telemetry.alt_pcm_underrun_events = s.telemetry.alt_pcm_underrun_events.saturating_add(alt_underrun);
        s.telemetry.main_recovery_skipped_samples = s.telemetry.main_recovery_skipped_samples.saturating_add(main_recovery_skipped);
        s.telemetry.alt_recovery_skipped_samples = s.telemetry.alt_recovery_skipped_samples.saturating_add(alt_recovery_skipped);
        // Activity is computed from the same flags and mode evidence held under
        // this lock, so it matches the PCM just returned.
        let activity = combine_activity(
            stream_activity(s.main_audio.as_ref(), AudioRole::Main, s.main_audio_visible, main_output, s.audio_mode),
            stream_activity(s.alt_audio.as_ref(), AudioRole::Alt, s.alt_audio_visible, alt_output, s.audio_mode),
        );
        // Snapshot ring occupancy/overflow for diagnostics (cheap; no allocation).
        if let Some(st) = s.main_audio.as_mut().and_then(|a| a.ring.as_mut()).map(|r| r.stat()) {
            s.telemetry.main_ring_readable_samples = st.readable as u64;
            s.telemetry.main_ring_capacity_samples = st.capacity as u64;
            s.telemetry.main_ring_overflow_samples = st.overflow as u64;
        }
        if let Some(st) = s.alt_audio.as_mut().and_then(|a| a.ring.as_mut()).map(|r| r.stat()) {
            s.telemetry.alt_ring_readable_samples = st.readable as u64;
            s.telemetry.alt_ring_capacity_samples = st.capacity as u64;
            s.telemetry.alt_ring_overflow_samples = st.overflow as u64;
        }
        Some(activity)
    }
}

/// Activity of one receiver-local stream, from its current readiness and
/// the output flag accumulated over the read.
fn stream_activity(
    audio: Option<&Audio>,
    role: AudioRole,
    visible: bool,
    output: bool,
    evidence: AudioModeEvidence,
) -> Activity {
    let Some(audio) = audio else { return Activity::Idle; };
    classify_stream(StreamSample {
        role,
        audio_type: audio.audio_type,
        ready: visible && audio.is_ready(),
        output,
        evidence,
    })
}

fn valid_multi_report(report: &[u8; 12], width: u16, height: u16) -> bool {
    report.chunks_exact(6).enumerate().all(|(id, slot)| {
        slot[0] == id as u8 && slot[1] <= 1
            && u16::from_le_bytes([slot[2], slot[3]]) <= width
            && u16::from_le_bytes([slot[4], slot[5]]) <= height
    })
}

fn lab_matching_hid(info: &InfoMessageResponse, descriptor: &[u8]) -> Option<HidDevice> {
    let mut matches=info.hid_devices.iter().filter(|d|d.display_uuid==DISPLAY_UUID && d.hid_descriptor.as_ref()==descriptor);
    let first=matches.next()?;
    // A duplicate UUID with any descriptor is also ambiguous.
    if matches.next().is_some() || info.hid_devices.iter().filter(|d|d.uuid==first.uuid).count()!=1 || first.uuid.is_empty() {return None;}
    Some(first.clone())
}

fn lab_protocol_details(info: &InfoMessageResponse) -> catplay_desktop::lab::ProtocolDetails {
    let mut rows = Vec::with_capacity(160);
    let mut omitted = 0usize;
    let mut row = |name: String, value: String| {
        if rows.len() < 160 { rows.push((name, value.chars().take(256).collect())); } else { omitted += 1; }
    };
    row("AirPlay feature mask".into(), format!("0x{:016X}", info.features.bits()));
    row("AirPlay status mask".into(), format!("0x{:02X}", info.status_flags.bits()));
    row("Extended features".into(), format!("{:?}", info.extended_features));
    row("Limited UI elements".into(), format!("{:?}", info.limited_ui_elements));
    row("HEVC info at sink hook".into(), info.hevc_info.is_some().to_string());
    row("Low-power keepalive".into(), info.keep_alive_low_power.to_string());
    row("Keepalive stats body".into(), info.keep_alive_send_stats_as_body.to_string());
    row("Night mode".into(), format!("{:?}", info.night_mode.as_ref().map(|v| **v)));
    row("Limited UI".into(), (*info.limited_ui).to_string());
    row("Right hand drive".into(), (*info.right_hand_drive).to_string());
    for (i, d) in info.displays.iter().take(8).enumerate() {
        row(format!("Display {} geometry", i+1), format!("{}x{} / {:?} FPS",d.width_pixels,d.height_pixels,d.max_fps));
        row(format!("Display {} physical mm", i+1), format!("{}x{}",d.width_physical,d.height_physical));
        row(format!("Display {} features",i+1),format!("{:?}",d.features));
        row(format!("Display {} primary input",i+1),format!("{:?}",d.primary_input_device));
        row(format!("Display {} stream",i+1),format!("{:?}",d.stream_type));
        row(format!("Display {} view areas",i+1),d.view_areas.as_ref().map_or(0,Vec::len).to_string());
    }
    for (i, a) in info.audio_formats.iter().take(24).enumerate() {
        row(format!("Audio {} stream/type",i+1),format!("{:?} / {:?}",a.stream_type,a.audio_type));
        row(format!("Audio {} input mask",i+1),a.audio_input_formats.map(|v|format!("0x{:X}",v.bits())).unwrap_or("None".into()));
        row(format!("Audio {} output mask",i+1),a.audio_output_formats.map(|v|format!("0x{:X}",v.bits())).unwrap_or("None".into()));
        row(format!("Audio {} input formats",i+1),a.audio_input_formats.map(|v|format!("{v:?}")).unwrap_or("None".into()));
        row(format!("Audio {} output formats",i+1),a.audio_output_formats.map(|v|format!("{v:?}")).unwrap_or("None".into()));
    }
    for (i, a) in info.audio_latencies.iter().take(24).enumerate() {
        row(format!("Latency {} stream/type",i+1),format!("{:?} / {:?}",a.stream_type,a.audio_type));
        row(format!("Latency {} in/out us",i+1),format!("{:?} / {:?}",a.input_latency_micros.as_ref().map(|v|**v),a.output_latency_micros.as_ref().map(|v|**v)));
    }
    if omitted > 0 || info.displays.len()>8 || info.audio_formats.len()>24 || info.audio_latencies.len()>24 {
        rows.push(("Detail limit".into(),"Additional rows omitted".into()));
    }
    catplay_desktop::lab::ProtocolDetails { rows }
}

impl PresentationSource for Desktop {
    fn lab_observation(&self) -> Option<catplay_desktop::lab::Observation> {
        let s = self.0.try_lock().ok()?;
        let audio = |a: &Option<Audio>| a.as_ref().map(|a| (a.format.sample_rate, a.format.channels_per_frame as u16, a.playing));
        let session=catplay_desktop::lab::Session {
            connected: s.session.is_some(),
            screen_owned: s.visible,
            screen_configured: s.configured,
            active_display: (s.session.is_some() && s.screen.is_some() && s.configured && s.visible)
                .then_some((s.display.width,s.display.height,s.display.fps)),
            advertised: s.lab_advertised,
            main: audio(&s.main_audio), alt: audio(&s.alt_audio),
            main_owned: s.main_audio_visible, alt_owned: s.alt_audio_visible,
            microphone_enabled: s.microphone_factory.is_some(),
            microphone_negotiated: s.microphone.upgrade().is_some(),
            generation: s.video_generation,
            reconnect_required: s.reconnect_required,
            input: s.lab_input_caps,
        };
        Some(catplay_desktop::lab::Observation {
            session, protocol:s.lab_protocol.clone(), events:s.lab_events.iter().copied().collect()
        })
    }
    fn lab_command(&self, cmd: catplay_desktop::lab::Command, generation: u64) -> Option<catplay_desktop::lab::Receipt> {
        use catplay_carplay::{msg::{Command, CommandSetNightMode, CommandSetLimitedUI}, rtsp_frame::HttpStatus};
        use catplay_desktop::lab::{Command as LabCommand, Receipt, Outcome};
        let mut s = self.0.try_lock().ok()?;
        if s.session.is_none() || s.screen.is_none() || !s.visible || !s.configured || s.video_generation != Some(generation) { return None; }
        let command = match cmd {
            LabCommand::DayMode | LabCommand::NightMode =>
                Command::SetNightMode(CommandSetNightMode { night_mode: cmd == LabCommand::NightMode }),
            LabCommand::LimitUi | LabCommand::RestoreUi =>
                Command::SetLimitedUI(CommandSetLimitedUI { limited_ui: cmd == LabCommand::LimitUi }),
            LabCommand::TouchTest | LabCommand::Input(_) => return None,
        };
        let h = s.handle.as_ref()?;
        let receipt = Receipt::default();
        let result = receipt.clone();
        h.send_command_observed(command, Box::new(move |response| {
            result.complete(match response {
                Ok(r) if r.status == HttpStatus::Ok => Outcome::Accepted,
                Ok(_) => Outcome::Rejected,
                Err(RtspError::Timeout) => Outcome::TimedOut,
                Err(_) => Outcome::Failed,
            });
        })).ok()?;
        s.lab_event(cmd.label());
        Some(receipt)
    }
    fn lab_touch(&self, generation: u64, point: (u16, u16), down: bool) -> bool {
        // Same ownership lock and HID path as normal touch. Release must not
        // be lost to transient lock contention; stale releases never target a
        // replacement generation. Ownership reset already releases old touch.
        let mut s = self.0.lock().unwrap();
        if !s.visible || !s.configured || s.screen.is_none() || s.video_generation != Some(generation) { return false; }
        if point.0 > 1000 || point.1 > 1000 || !s.lab_input_caps.single_touch ||
            s.hid.hid_descriptor.as_ref()!=TouchScreenSingleReport::descriptor(s.display.width,s.display.height).as_slice() {
            return false;
        }
        let x = (u32::from(s.display.width) * u32::from(point.0) / 1000) as u16;
        let y = (u32::from(s.display.height) * u32::from(point.1) / 1000) as u16;
        let [xl,xh] = x.to_le_bytes();
        let [yl,yh] = y.to_le_bytes();
        let report = [u8::from(down),xl,xh,yl,yh];
        if down && s.last_touch.is_some() { return false; }
        if !down && !matches!(s.last_touch, Some(LastTouch::Single(r)) if r == [1,xl,xh,yl,yh]) { return false; }
        let Some(h) = s.handle.as_ref() else { return false; };
        h.send_hid_report(Instant::now(), &s.hid, &report);
        s.last_touch = down.then_some(LastTouch::Single(report));
        s.lab_event(if down {"Lab touch pressed"} else {"Lab touch released"});
        true
    }
    fn lab_input(&self, generation: u64, action: catplay_desktop::lab::InputAction) -> bool {
        use catplay_desktop::lab::InputPulse;
        let Ok(mut s)=self.0.try_lock() else {return false;};
        if s.session.is_none() || s.screen.is_none() || !s.visible || !s.configured ||
            s.video_generation != Some(generation) || !s.lab_input_caps.allows(action) {return false;}
        let Some(handle)=s.handle.as_ref() else {return false;};
        let pulse=action.pulse();
        let (device,press,release):(&HidDevice,&[u8],&[u8])=match &pulse {
            InputPulse::Knob(a,b)=>{let Some(d)=s.lab_knob.as_ref() else {return false;}; (d,a,b)},
            InputPulse::Media(a,b)=>{let Some(d)=s.lab_media.as_ref() else {return false;}; (d,a,b)},
        };
        // Hold the ownership lock for both reports, preventing the neutral
        // report from ever being sent to a replacement session.
        let now=Instant::now();
        handle.send_hid_report(now,device,press);
        handle.send_hid_report(now,device,release);
        s.lab_event(action.label());
        true
    }
    fn lab_request_keyframe(&self) -> bool {
        let Ok(s) = self.0.try_lock() else { return false; };
        if s.session.is_none() || s.screen.is_none() || !s.visible { return false; }
        if let Some(h) = &s.handle { h.request_keyframe(); true } else { false }
    }

    fn diagnostics(&self) -> Option<SourceDiagnostics> {
        let s = self.0.try_lock().ok()?;
        let t = s.telemetry_snapshot();
        Some(SourceDiagnostics {
            video_received: t.video_received,
            video_keyframes: t.video_keyframes,
            video_nals: t.video_nals,
            video_bytes: t.video_bytes,
            video_invalid_timestamps: t.invalid_timestamps,
            video_oversized: t.queue.oversized,
            video_stale: t.queue.stale,
            video_generation_changes: t.generation_changes,
            video_accepted: t.queue.accepted,
            video_overflows: t.queue.overflows,
            video_awaiting_keyframe: t.queue.awaiting_keyframe,
            video_queue_depth: s.queue.depth(),
            video_queue_bytes: s.queue.queued_bytes(),
            video_queue_oldest_us: s.queue.oldest_age_us(Instant::now()),
            video_queue_pts_span_us: s.queue.pts_span_us(),
            video_queue_popped: t.queue.popped,
            video_queue_residence_us: t.queue.residence_us,
            video_queue_residence_max_us: t.queue.residence_max_us,
            main_pcm_short_frames: t.main_pcm_short_frames,
            alt_pcm_short_frames: t.alt_pcm_short_frames,
            pcm_lock_misses: self.2.load(std::sync::atomic::Ordering::Relaxed),
            main_pcm_underrun_events: t.main_pcm_underrun_events,
            alt_pcm_underrun_events: t.alt_pcm_underrun_events,
            main_ring_readable_samples: t.main_ring_readable_samples,
            alt_ring_readable_samples: t.alt_ring_readable_samples,
            main_ring_capacity_samples: t.main_ring_capacity_samples,
            alt_ring_capacity_samples: t.alt_ring_capacity_samples,
            main_ring_overflow_samples: t.main_ring_overflow_samples,
            alt_ring_overflow_samples: t.alt_ring_overflow_samples,
            main_recovery_skipped_samples: t.main_recovery_skipped_samples,
            alt_recovery_skipped_samples: t.alt_recovery_skipped_samples,
        })
    }
    fn microphone_peak_percent(&self) -> Option<u8> {
        self.0.lock().unwrap().microphone.upgrade()?.peak_percent()
    }

    fn microphone_state(&self) -> catplay_desktop::MicrophoneState {
        let s = self.0.lock().unwrap();
        if s.microphone_factory.is_none() {
            if cfg!(feature = "cpal-capture") { catplay_desktop::MicrophoneState::Off }
            else { catplay_desktop::MicrophoneState::Unavailable }
        } else if s.microphone_reconnect_required {
            catplay_desktop::MicrophoneState::ReconnectRequired
        } else if let Some(lease) = s.microphone.upgrade() {
            match lease.capture_status() {
                "running" => catplay_desktop::MicrophoneState::Running,
                "failed" | "revoked" => catplay_desktop::MicrophoneState::Failed,
                _ => catplay_desktop::MicrophoneState::Negotiated,
            }
        } else {
            catplay_desktop::MicrophoneState::Enabled
        }
    }

    fn pop_video(&self) -> Option<(Instant, Frame)> {
        Desktop::pop_video(self)
    }
    fn is_current(&self, generation: u64) -> bool {
        Desktop::is_current(self, generation)
    }
    fn can_retain(&self, ownership_epoch: u64) -> bool {
        Desktop::can_retain(self, ownership_epoch)
    }
    fn is_projection_active(&self) -> bool {
        Desktop::is_projection_active(self)
    }
    fn decoder_failed(&self, generation: u64) {
        Desktop::decoder_failed(self, generation);
    }
    fn send_touch(&self, generation: u64, report: [u8; 5]) -> bool {
        Desktop::send_touch(self, generation, report)
    }
    fn supports_controls(&self) -> bool { true }
    fn send_control(&self, generation: u64, action: Action) -> bool {
        Desktop::send_control(self, generation, action)
    }
    fn hevc_decoder_ready(&self, ready: bool) {
        let mut s = self.0.lock().unwrap();
        s.hevc_decoder_ready = ready;
        if !ready {
            // A lost presentation decoder invalidates existing permission.
            s.hevc_session_ready = false;
            s.hevc_negotiated = false;
        }
    }
    fn native_touch_capture_ready(&self, ready: bool) {
        let mut s = self.0.lock().unwrap();
        if !ready && s.capture_ready { s.release_touch(); }
        s.capture_ready = ready;
    }
    fn multitouch_active(&self, generation: u64) -> bool {
        let s = self.0.lock().unwrap();
        s.multi_advertised && s.capture_ready && s.visible && s.configured
            && s.screen.is_some() && s.video_generation == Some(generation)
    }
    fn send_multitouch(&self, generation: u64, report: [u8; 12]) -> bool {
        Desktop::send_multitouch(self, generation, report)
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
    fn read_pcm_epoch(&self, id: u64, epoch: u64, out: &mut [i16]) -> bool {
        self.read_pcm_epoch_locked(id, epoch, out)
    }
    fn audio_valid(&self, id: u64) -> bool {
        // Contention is not revocation. The atomic epoch and locked PCM
        // read fence prevent stale samples from crossing an ownership change.
        // A transient WouldBlock must not cancel a healthy playback session.
        let s = match self.0.try_lock() {
            Ok(s) => s,
            Err(std::sync::TryLockError::WouldBlock) => return true,
            Err(std::sync::TryLockError::Poisoned(_)) => return false,
        };
        s.output_audio_id == id && s.speaker_output_allowed() &&
            ((s.main_audio_visible && s.main_audio.as_ref().is_some_and(Audio::is_ready)) ||
             (s.alt_audio_visible && s.alt_audio.as_ref().is_some_and(Audio::is_ready)))
    }
    fn speaker_output_owned(&self) -> bool {
        // Contention remains silent at read/output fences, not revocation.
        match self.0.try_lock() {
            Ok(s) => s.speaker_output_allowed(),
            Err(std::sync::TryLockError::WouldBlock) => true,
            Err(std::sync::TryLockError::Poisoned(_)) => false,
        }
    }
    fn audio_epoch(&self, _id: u64) -> u64 {
        // Atomic playback validity epoch; lock-free. Paired with read_pcm and
        // rechecked before output. Revoked/reacquired ownership bumps it.
        self.1.load(std::sync::atomic::Ordering::Acquire)
    }
    fn display_size(&self) -> (u16, u16) {
        let s = self.0.lock().unwrap();
        (s.display.width, s.display.height)
    }
    fn active_view_rect(&self) -> Option<catplay_desktop::ViewRect> {
        self.0.lock().unwrap().active_view_rect
    }
    fn active_display(&self) -> Option<(u16, u16, u32)> {
        let s = self.0.lock().unwrap();
        (s.session.is_some() && s.screen.is_some() && s.configured && s.visible)
            .then_some((s.display.width, s.display.height, s.display.fps))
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
        s.hevc_session_ready = s.hevc_decoder_ready;
        s.lab_event("Session opened");
        self.id = Some(id);
        s.handle = Some(session);
        s.visible = true;
        // Default until on_modes arrives: controller-owned main; alt follows mode policy.
        s.main_audio_visible = true;
        s.alt_audio_visible = false;
        s.origin = Instant::now();
        s.bump_audio_epoch();
        Ok(())
    }
    async fn negotiate_features(&mut self, offered: &[ControllerFeature]) -> Vec<ControllerFeature> {
        let mut s = self.desktop.0.lock().unwrap();
        if self.id.is_none() || s.session != self.id {
            return vec![];
        }
        s.hevc_negotiated = s.hevc_session_ready && s.hevc_decoder_ready && offered.contains(&ControllerFeature::Hevc);
        // Default-off dual gate: never advertise viewAreas unless both the
        // declaration is valid and the caller opted in.
        s.sync_view_area_declaration(catplay_carplay::msg::view_area_declaration_enabled(false));
        let view_areas =
            offered.contains(&ControllerFeature::ViewAreas) && s.view_area.is_some();
        if let Some(view_area) = s.view_area.as_mut() {
            view_area.set_negotiated(view_areas);
        }
        let mut features = Vec::new();
        if s.hevc_negotiated { features.push(ControllerFeature::Hevc); }
        if view_areas { features.push(ControllerFeature::ViewAreas); }
        features
    }

    async fn on_info(&mut self, info: &mut InfoMessageResponse) {
        let mut s = self.desktop.0.lock().unwrap();
        if s.session != self.id || self.id.is_none() {
            return;
        }
        if !s.info_sent {
            // Never switch HID format after a screen has been opened. If capture
            // wasn't ready at the first /info, retain single-touch until reconnect.
            s.multi_advertised = s.multi_requested && s.capture_ready && s.screen.is_none();
            if s.multi_requested {
                eprintln!("desktop touch: {}", if s.multi_advertised { "experimental two-contact HID advertised" } else { "single-contact fallback (native multitouch not ready before /info)" });
            }
            s.hid = hid_for_display(&s.display, s.multi_advertised);
            s.info_sent = true;
        }
        info.hevc_info = (s.hevc_session_ready && s.hevc_decoder_ready).then(HevcInfo::default);
        info.right_hand_drive = s.display.right_hand_drive.into();
        info.night_mode = s.display.initial_night_mode.map(Into::into);
        s.sync_view_area_declaration(catplay_carplay::msg::view_area_declaration_enabled(false));
        let mut display = Display {
            features: if s.multi_advertised { DisplayFeature::HIGHFI_TOUCH } else { DisplayFeature::default() },
            primary_input_device: s.multi_advertised.then_some(PrimaryInputDevice::TouchScreen),
            uuid: DISPLAY_UUID.into(),
            width_pixels: u32::from(s.display.width),
            height_pixels: u32::from(s.display.height),
            max_fps: Some(s.display.fps),
            ..Default::default()
        };
        if let Some(declaration) = s.display.view_area_declaration.as_ref() {
            display.apply_view_area_declaration_gated(
                declaration,
                catplay_carplay::msg::view_area_declaration_enabled(false),
            );
        }
        info.displays.push(display);
        info.hid_devices.push(s.hid.clone());
        info.hid_devices.extend(control_devices());
        // Core inserts generic duplex defaults before invoking this sink hook.
        // Preserve output formats (including call/Siri playback), but remove
        // every input format and input latency when no capture is authorized.
        let enabled = s.microphone_factory.is_some();
        if !enabled {
            for audio in &mut info.audio_formats { audio.audio_input_formats = None; }
            for latency in &mut info.audio_latencies { latency.input_latency_micros = None; }
        }
        if catplay_desktop::diagnostics::diagnostic() { eprintln!("MIC_ADVERTISE session={:?} enabled={} input_formats={}", s.session, enabled,
            info.audio_formats.iter().filter(|a| a.audio_input_formats.is_some()).count()); }
        // Keep the lab hook after all HID registrations, including #470/#555
        // when integrated. The lab does not invent or advertise devices.
        s.lab_knob = lab_matching_hid(info,&catplay_hid::KnobReport::descriptor());
        s.lab_media = lab_matching_hid(info,&catplay_hid::MediaButtonsReport::descriptor());
        let touch=lab_matching_hid(info,&TouchScreenSingleReport::descriptor(s.display.width,s.display.height));
        s.lab_input_caps=catplay_desktop::lab::InputCapabilities {
            single_touch:!s.multi_advertised && touch.is_some_and(|d|d.uuid==s.hid.uuid),
            knob:s.lab_knob.is_some(),media:s.lab_media.is_some(),
        };
        s.lab_protocol = Some(Arc::new(lab_protocol_details(info)));
        s.lab_event("Receiver info advertised");
        s.lab_advertised = Some(catplay_desktop::lab::Advertised {
            display: (s.display.width,s.display.height,s.display.fps),
            displays: info.displays.len(), hid_devices: info.hid_devices.len(),
            audio_input_rows: info.audio_formats.iter().filter(|a| a.audio_input_formats.is_some()).count(),
            audio_output_rows: info.audio_formats.iter().filter(|a| a.audio_output_formats.is_some()).count(),
            audio_latency_rows: info.audio_latencies.len(),
        });
    }
    async fn on_view_area_request(
        &mut self,
        request: &catplay_carplay::msg::CommandRequestViewArea,
    ) -> Option<catplay_carplay::msg::CommandUpdateViewArea> {
        let mut s = self.desktop.0.lock().unwrap();
        if self.id.is_none() || s.session != self.id || request.uuid != DISPLAY_UUID {
            return None;
        }
        s.request_view_area_now(u64::from(request.view_area_index))
    }
    async fn on_modes(&mut self, modes: &AirPlayModeState) {
        let mut s = self.desktop.0.lock().unwrap();
        if s.session != self.id || self.id.is_none() {
            return;
        }
        let visible = modes.screen.entity() == EntityEnum::Controller;
        let main_audio_visible = modes.main_audio.entity() == EntityEnum::Controller;
        // Alt/nav/speech prompt eligibility is independent of main audio ownership.
        // Grounded in AirPlayModeState: turn_by_turn and speech are separate app states.
        let alt_audio_visible =
            modes.turn_by_turn == EntityEnum::Controller || modes.speech.entity == EntityEnum::Controller;
        s.audio_mode = AudioModeEvidence {
            call: modes.phone_call == EntityEnum::Controller,
            recognition: modes.speech.entity == EntityEnum::Controller
                && modes.speech.mode == SpeechMode::RecognizingSpeech,
            prompt: modes.turn_by_turn == EntityEnum::Controller
                || (modes.speech.entity == EntityEnum::Controller
                    && modes.speech.mode == SpeechMode::Speaking),
        };

        if visible != s.visible || main_audio_visible != s.main_audio_visible || alt_audio_visible != s.alt_audio_visible {
            s.telemetry.mode_changes += 1;
            if catplay_desktop::diagnostics::audio() { eprintln!(
                "[catplay-audio] on_modes change: visible={} main_audio_visible={} alt_audio_visible={} (screen={:?}, main={:?}, turn_by_turn={:?}, speech={:?})",
                visible, main_audio_visible, alt_audio_visible, modes.screen.entity(), modes.main_audio.entity(), modes.turn_by_turn, modes.speech.entity
            ); }
            if catplay_desktop::diagnostics::diagnostic() { eprintln!("AUDIO_MODE session={:?} screen={} main={} alt={}", s.session, visible, main_audio_visible, alt_audio_visible); }
            s.lab_event("Audio/screen ownership changed");
        }
        if main_audio_visible != s.main_audio_visible || alt_audio_visible != s.alt_audio_visible { s.bump_audio_epoch(); }
        if main_audio_visible != s.main_audio_visible {
            s.main_audio_visible = main_audio_visible;
            if !main_audio_visible {
                if let Some(a) = s.main_audio.as_mut() {
                    a.converter.reset();
                    drain_ring(a.ring.as_mut());
                }
            } else {
                // Return to controller-owned main without stale replay.
                if let Some(a) = s.main_audio.as_mut() {
                    a.converter.reset();
                    drain_ring(a.ring.as_mut());
                }
            }
        }
        if alt_audio_visible != s.alt_audio_visible {
            s.alt_audio_visible = alt_audio_visible;
            if let Some(a) = s.alt_audio.as_mut() {
                a.converter.reset();
                drain_ring(a.ring.as_mut());
            }
        }

        if !s.main_audio_visible { s.revoke_microphone(); }
        if visible != s.visible {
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
        s.lab_event("Screen stream opened");
        s.configured = false;
        s.bump_epoch();
        s.reset_video();
        Ok(Box::new(Screen {
            desktop: self.desktop.clone(),
            id,
            config: None,
            structure: Default::default(),
            structure_logged: None,
        }))
    }
    async fn open_audio(
        &mut self,
        latency: Duration,
        stream: StreamType,
        audio_type: AudioType,
        wire_format: AudioFormat,
        format: AudioStreamBasicDescription,
        duplex: bool,
    ) -> RtspResult<AudioPlayerBox<i16>> {
        if catplay_desktop::diagnostics::diagnostic() { eprintln!("AUDIO_SETUP session={:?} stream={stream:?} type={audio_type:?} wire_format={wire_format:?} duplex={duplex} rate={} channels={} bits={} latency_ms={}",
            self.id, format.sample_rate, format.channels_per_frame, format.bits_per_channel, latency.as_millis()); }
        let Some(role) = AudioRole::from_stream_type(stream) else {
            if catplay_desktop::diagnostics::audio() { eprintln!("[catplay-audio] open_audio rejected: unsupported stream={:?}", stream); }
            return Err(RtspError::NotSupported);
        };
        if duplex && role != AudioRole::Main {
            if catplay_desktop::diagnostics::audio() { eprintln!("[catplay-audio] open_audio rejected: duplex on non-main stream={:?}", stream); }
            return Err(RtspError::NotSupported);
        }
        if !format.format.is_pcm()
            || format.bits_per_channel != 16
            || !matches!(format.channels_per_frame, 1 | 2)
            || !(MIN_RATE..=MAX_RATE).contains(&format.sample_rate)
        {
            if catplay_desktop::diagnostics::audio() { eprintln!(
                "[catplay-audio] open_audio rejected: fmt pcm={} bits={} ch={} rate={}",
                format.format.is_pcm(), format.bits_per_channel, format.channels_per_frame, format.sample_rate
            ); }
            return Err(RtspError::NotSupported);
        }
        if catplay_desktop::diagnostics::audio() { eprintln!(
            "[catplay-audio] open_audio ok: stream={:?} role={:?} rate={} ch={} duplex={}",
            stream, role, format.sample_rate, format.channels_per_frame, duplex
        ); }
        let src = AudioSpec::new(format.sample_rate, format.channels_per_frame as u16);
        let dst = AudioSpec::new(OUTPUT_RATE, OUTPUT_CHANNELS);
        let converter = AudioConverter::new(src, dst).map_err(|_| RtspError::NotSupported)?;
        let mut s = self.desktop.0.lock().unwrap();
        if s.session != self.id || self.id.is_none() {
            return Err(RtspError::Closed);
        }
        if duplex && (s.microphone_factory.is_none() || !s.main_audio_visible) {
            eprintln!("AUDIO_REJECT reason=duplex_gate mic_enabled={} main_owned={}", s.microphone_factory.is_some(), s.main_audio_visible);
            return Err(RtspError::NotSupported);
        }
        if s.audio_slot(role).is_some() {
            eprintln!("AUDIO_REJECT reason=stream_conflict stream={stream:?}");
            return Err(RtspError::StreamConflict(stream));
        }
        if !s.has_any_audio() {
            // Last-stream replacement/session boundary: rotate output id.
            s.output_audio_id = s.next();
        }
        let id = s.next();
        let output_audio_id = s.output_audio_id;
        s.lab_event(if duplex { "Duplex audio opened" } else { "Playback audio opened" });
        *s.audio_slot_mut(role) = Some(Audio {
            id,
            _role: role,
            _stream_type: stream,
            audio_type,
            format,
            latency,
            ring: None,
            playing: false,
            converter,
            #[cfg(test)]
            overflow_converter_resets: 0,
            silent_run_chunks: ALT_PROMPT_HOLD_CHUNKS,
            duplex_stream: duplex.then_some(stream),
        });
        if catplay_desktop::diagnostics::diagnostic() { eprintln!("AUDIO_ACCEPT session={:?} stream={stream:?} id={id} output_id={output_audio_id}", self.id); }
        s.bump_audio_epoch();
        Ok(Box::new(Player {
            desktop: self.desktop.clone(),
            id,
        }))
    }

    async fn open_microphone(
        &mut self,
        stream: StreamType,
        audio_type: AudioType,
        format: AudioStreamBasicDescription,
    ) -> RtspResult<AudioRecorderBox<i16>> {
        if catplay_desktop::diagnostics::diagnostic() { eprintln!("MIC_SETUP session={:?} stream={stream:?} type={audio_type:?} rate={} channels={} bits={}",
            self.id, format.sample_rate, format.channels_per_frame, format.bits_per_channel); }
        let (factory, lease, device) = {
            let mut s = self.desktop.0.lock().unwrap();
            if self.id.is_none() || s.session != self.id {
                eprintln!("MIC_REJECT reason=stale_session");
                return Err(RtspError::Closed);
            }
            if !s.main_audio_visible || !s.main_audio.as_ref().is_some_and(|a| a.duplex_stream == Some(stream))
                || !format.format.is_pcm() || format.bits_per_channel != 16
                || !matches!(format.channels_per_frame, 1 | 2) || format.sample_rate == 0 {
                eprintln!("MIC_REJECT reason=ownership_or_format main_owned={} duplex_present={}", s.main_audio_visible,
                    s.main_audio.as_ref().is_some_and(|a| a.duplex_stream == Some(stream)));
                return Err(RtspError::NotSupported);
            }
            if s.microphone_reconnect_required || !s.microphone_focus_allows_capture() {
                eprintln!("MIC_REJECT reason=reconnect_or_split_focus");
                return Err(RtspError::NotSupported);
            }
            let factory = s.microphone_factory.clone().ok_or_else(|| {
                eprintln!("MIC_REJECT reason=permission_disabled");
                RtspError::NotSupported
            })?;
            if s.microphone.upgrade().is_some() {
                eprintln!("MIC_REJECT reason=stream_conflict");
                return Err(RtspError::StreamConflict(stream));
            }
            let lease = Arc::new(MicrophoneLease::default());
            s.microphone = Arc::downgrade(&lease);
            s.lab_event("Microphone lease created");
            (factory, lease, s.microphone_device.clone())
        };
        if catplay_desktop::diagnostics::diagnostic() { eprintln!("MIC_ACCEPT session={:?} stream={stream:?}", self.id); }
        Ok(factory(lease, device))
    }

}

// Bounded, payload-free structure summary. NAL counts alone do not establish
// compressed-domain composition compatibility.
#[derive(Default)]
struct H264Structure {
    frames: u64,
    nals: [u64; 32],
    multi_slice: u64,
    max_slices: u64,
    bytes: u64,
    last_idr_pts: Option<u64>,
    min_idr_gap_us: Option<u64>,
    max_idr_gap_us: u64,
}
impl H264Structure {
    fn observe(&mut self, headers: impl Iterator<Item = u8>, bytes: usize, pts: u64) {
        let mut slices = 0u64;
        let mut idr = false;
        for header in headers {
            let kind = usize::from(header & 31);
            self.nals[kind] = self.nals[kind].saturating_add(1);
            if (1..=5).contains(&kind) { slices += 1; }
            idr |= kind == 5;
        }
        self.frames = self.frames.saturating_add(1);
        self.bytes = self.bytes.saturating_add(bytes as u64);
        self.multi_slice += u64::from(slices > 1);
        self.max_slices = self.max_slices.max(slices);
        if idr {
            if let Some(gap) = self.last_idr_pts.and_then(|last| pts.checked_sub(last)) {
                self.min_idr_gap_us = Some(self.min_idr_gap_us.map_or(gap, |min| min.min(gap)));
                self.max_idr_gap_us = self.max_idr_gap_us.max(gap);
            }
            self.last_idr_pts = Some(pts);
        }
    }
    fn log(&self) {
        eprintln!("video_bitstream: codec=h264 access_units={} bytes={} multi_slice={} max_slices={} nal_counts_by_type_0_to_31={:?} idr_gap_min_us={:?} idr_gap_max_us={}", self.frames, self.bytes, self.multi_slice, self.max_slices, self.nals, self.min_idr_gap_us, self.max_idr_gap_us);
    }
}

/// Validate the actual SPS, not a potentially misleading hvcC profile hint.
mod hevc_main {
    struct Bits { data: Vec<u8>, pos: usize }
    impl Bits {
        fn read(&mut self, n: usize) -> Option<u32> {
            if n > 32 || self.pos.checked_add(n)? > self.data.len()*8 { return None; }
            let mut v = 0;
            for _ in 0..n {
                v = (v<<1) | u32::from((self.data[self.pos/8] >> (7-self.pos%8)) & 1);
                self.pos += 1;
            }
            Some(v)
        }
        fn skip(&mut self, n: usize) -> Option<()> {
            self.pos = self.pos.checked_add(n)?;
            (self.pos <= self.data.len()*8).then_some(())
        }
        fn ue(&mut self) -> Option<u32> {
            let mut zeros = 0;
            while self.read(1)? == 0 {
                zeros += 1;
                if zeros > 31 { return None; }
            }
            ((1u32<<zeros)-1).checked_add(self.read(zeros)?)
        }
    }
    pub(super) fn sps(nal: &[u8]) -> bool { inspect_sps(nal) == Some(()) }
    fn inspect_sps(nal: &[u8]) -> Option<()> {
        if !(3..=65536).contains(&nal.len()) || nal[0] != 66 || nal[1] != 1 { return None; }
        let mut bits = Bits { data: Vec::with_capacity(nal.len()-2), pos: 0 };
        let mut zeros = 0;
        for (i,&byte) in nal[2..].iter().enumerate() {
            if zeros >= 2 && byte == 3 {
                if *nal.get(i+3)? > 3 { return None; }
                zeros = 0;
                continue;
            }
            bits.data.push(byte);
            zeros = if byte==0 {zeros+1} else {0};
        }
        bits.skip(4)?;
        let layers = bits.read(3)? as usize;
        if layers > 6 { return None; }
        bits.skip(1)?;
        // Main profile only, general_profile_space=0; tier is irrelevant.
        if bits.read(8)? & 0xdf != 1 { return None; }
        bits.skip(32+48+8)?;
        let mut flags = [(false,false);7];
        for item in flags.iter_mut().take(layers) { *item=(bits.read(1)?!=0,bits.read(1)?!=0); }
        if layers>0 { bits.skip((8-layers)*2)?; }
        for &(profile,level) in flags.iter().take(layers) {
            if profile { bits.skip(88)?; }
            if level { bits.skip(8)?; }
        }
        bits.ue()?; // sps_seq_parameter_set_id
        if bits.ue()? != 1 { return None; } // 4:2:0
        if bits.ue()? == 0 || bits.ue()? == 0 { return None; }
        if bits.read(1)? != 0 { for _ in 0..4 { bits.ue()?; } }
        if bits.ue()? != 0 || bits.ue()? != 0 { return None; } // 8-bit luma/chroma
        Some(())
    }
    pub(super) fn parameter_sets(config: &super::AvccConfigExtended) -> bool {
        let data = &config.avcc.sps_pps;
        let Ok(chunks) = super::AnnexBConverter::scan_only(data,config.avcc.nal_size_len,false) else { return false; };
        let mut found = [false;3];
        for c in chunks {
            let Some(nal) = data.get(c.prefix_start+c.prefix_len..c.prefix_start+c.prefix_len+c.data_size) else { return false; };
            if nal.len()<2 { return false; }
            let kind = (nal[0]>>1)&63;
            if (32..=34).contains(&kind) {
                if kind==33 && !sps(nal) { return false; }
                found[(kind-32) as usize]=true;
            }
        }
        found.into_iter().all(|v|v)
    }
}

struct Screen {
    structure: H264Structure,
    structure_logged: Option<Instant>,
    desktop: Desktop,
    id: u64,
    config: Option<AvccConfigExtended>,
}
impl Screen {
    fn stop(&mut self) {
        let mut s = self.desktop.0.lock().unwrap();
        if s.screen == Some(self.id) {
            s.lab_event("Screen stream closed");
            s.release_touch();
            s.screen = None;
            s.configured = false;
            s.queue.close();
            s.video_generation = None;
            s.bump_ownership();
            s.apply_pending_queue_limits();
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
        if config.width == 0
            || config.height == 0
            || config.width > 1920
            || config.height > 1080
            || config.avcc.sps_pps.is_empty()
            || config.avcc.sps_pps.len() > catplay_desktop::settings::VIDEO_QUEUE_BYTES_HIGH / 4
        {
            return Err(RtspError::NotSupported);
        }
        let mut s = self.desktop.0.lock().unwrap();
        if s.screen != Some(self.id) {
            return Err(RtspError::Closed);
        }
        if config.hevc && (!s.hevc_negotiated || !s.hevc_decoder_ready || !hevc_main::parameter_sets(&config)) {
            return Err(RtspError::NotSupported);
        }
        // The phone may repeat identical VideoConfig before IDRs. Treating
        // each repeat as a new screen epoch clears the presented raster and
        // touch, and requesting another IDR can create a feedback loop.
        // Only an actual codec change (or genuine ownership loss) invalidates.
        //
        // A view-area transition changes ONLY the in-band view rect while the
        // coded stream stays valid: it must not reset the decoder, bump the
        // video generation or drop touch. The crop is committed to the touch
        // transform only when it matches a declared area.
        if s.configured && self.config.as_ref().is_some_and(|old| old.same_codec(&config)) {
            s.observe_view_area_crop(config.view_rect);
            self.config = Some(config);
            return Ok(());
        }
        s.release_touch();
        s.bump_epoch();
        s.reset_video();
        s.observe_view_area_crop(config.view_rect);
        s.configured = true;
        s.lab_event("Video configuration changed");
        if catplay_desktop::diagnostics::video() {
            eprintln!("video_bitstream_config: codec={} width={} height={} parameter_set_bytes={} nal_length_size={}", if config.hevc {"hevc"} else {"h264"}, config.width, config.height, config.avcc.sps_pps.len(), config.avcc.nal_size_len);
        }
        self.structure = Default::default();
        self.structure_logged = None;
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
            || frame.config.as_ref().is_some_and(|c| !c.same_codec(config))
        {
            return Err(RtspError::NotSupported);
        }
        let chunks = AnnexBConverter::scan_only(&frame.data, config.avcc.nal_size_len, false)
            .map_err(|_| RtspError::ProtocolViolation("invalid Annex B frame"))?;
        if chunks.is_empty() {
            return Err(RtspError::Empty);
        }
        let mut key = false;
        for c in &chunks {
            let start = c.prefix_start + c.prefix_len;
            let nal = frame.data.get(start..start+c.data_size).ok_or(RtspError::NotSupported)?;
            let first = *nal.first().ok_or(RtspError::NotSupported)?;
            if config.hevc {
                if nal.len()<2 || nal[1]&7==0 || first&0x80!=0 { return Err(RtspError::NotSupported); }
                let kind = (first>>1)&63;
                if kind==33 && !hevc_main::sps(nal) { return Err(RtspError::NotSupported); }
                // Only closed IDR pictures, not CRA with leading references.
                key |= matches!(kind,19|20);
            } else {
                key |= NalType::from_byte(first)==NalType::IdrSlice;
            }
        }
        let mut s = self.desktop.0.lock().unwrap();
        if s.screen != Some(self.id) {
            return Err(RtspError::Closed);
        }
        if config.hevc && (!s.hevc_negotiated || !s.hevc_decoder_ready) { return Err(RtspError::NotSupported); }
        let current_byte_limit = s.queue.max_bytes();
        if frame.data.len() > current_byte_limit {
            return Err(RtspError::NotSupported);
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
        if !config.hevc && catplay_desktop::diagnostics::video() {
            self.structure.observe(chunks.iter().filter_map(|c| frame.data.get(c.prefix_start + c.prefix_len).copied()), frame.data.len(), pts);
            let now = Instant::now();
            if self.structure_logged.is_none_or(|last| now.duration_since(last) >= Duration::from_secs(5)) {
                self.structure.log();
                self.structure_logged = Some(now);
            }
        } else {
            // Do not bridge a disabled diagnostic interval when measuring GOP gaps.
            if self.structure_logged.take().is_some() { self.structure = Default::default(); }
        }
        let generation = s.video_generation.ok_or(RtspError::Closed)?;
        let ownership_epoch = s.ownership_epoch;
        s.telemetry.video_received = s.telemetry.video_received.saturating_add(1);
        s.telemetry.video_keyframes = s.telemetry.video_keyframes.saturating_add(u64::from(key));
        s.telemetry.video_nals = s.telemetry.video_nals.saturating_add(chunks.len() as u64);
        s.telemetry.video_bytes = s.telemetry.video_bytes.saturating_add(frame.data.len() as u64);
        match s.queue.push(Frame {
            codec: if config.hevc { catplay_desktop::VideoCodec::HevcMain } else { catplay_desktop::VideoCodec::H264 },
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
        let is_main = s.main_audio.as_ref().is_some_and(|a| a.id == self.id);
        let is_alt = s.alt_audio.as_ref().is_some_and(|a| a.id == self.id);
        if is_main {
            s.lab_event("Main audio closed");
            s.main_audio = None;
            s.revoke_microphone();
            s.bump_audio_epoch();
        } else if is_alt {
            s.lab_event("Alt audio closed");
            s.alt_audio = None;
            s.bump_audio_epoch();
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
        let a = if s.main_audio.as_ref().is_some_and(|a| a.id == self.id) {
            s.main_audio.as_mut()
        } else if s.alt_audio.as_ref().is_some_and(|a| a.id == self.id) {
            s.alt_audio.as_mut()
        } else {
            None
        }
        .ok_or(RtspError::Closed)?;
        if a.ring.is_some()
            || format.sample_rate != a.format.sample_rate
            || format.channels_per_frame != a.format.channels_per_frame
            || format.bits_per_channel != 16
            || !format.format.is_pcm()
        {
            if catplay_desktop::diagnostics::audio() { eprintln!(
                "[catplay-audio] player.init rejected id={} expected_rate={} got_rate={} expected_ch={} got_ch={}",
                self.id, a.format.sample_rate, format.sample_rate, a.format.channels_per_frame, format.channels_per_frame
            ); }
            return Err(RtspError::NotSupported);
        }
        a.ring = Some(ring);
        a.converter.reset();
        s.bump_audio_epoch();
        if catplay_desktop::diagnostics::audio() { eprintln!("[catplay-audio] player.init ok id={}", self.id); }
        Ok(())
    }
    fn on_event(&mut self, event: AudioPlayerEvent) {
        if !matches!(event, AudioPlayerEvent::Start | AudioPlayerEvent::Pause | AudioPlayerEvent::Stop) {
            return;
        }
        if catplay_desktop::diagnostics::audio() { eprintln!("[catplay-audio] player.on_event id={} event={:?}", self.id, event); }
        if event == AudioPlayerEvent::Stop {
            self.stop();
            return;
        }
        let mut s = self.desktop.0.lock().unwrap();
        let a = if s.main_audio.as_ref().is_some_and(|a| a.id == self.id) {
            s.main_audio.as_mut()
        } else if s.alt_audio.as_ref().is_some_and(|a| a.id == self.id) {
            s.alt_audio.as_mut()
        } else {
            None
        };
        if let Some(a) = a {
            let playing = match event {
                AudioPlayerEvent::Start => true,
                AudioPlayerEvent::Pause => false,
                _ => return,
            };
            if playing != a.playing {
                a.playing = playing;
                a.converter.reset();
                s.bump_audio_epoch();
                if catplay_desktop::diagnostics::audio() { eprintln!("[catplay-audio] player.playing id={} -> {}", self.id, playing); }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use catplay_carplay::audio::RingBuffer;
    fn pcm(rate: u32, channels: u16) -> AudioStreamBasicDescription {
        AudioStreamBasicDescription::fill_pcm(rate, 16, 16, channels as u8, false)
    }

    fn setup_session(d: &Desktop) -> u64 {
        let mut s = d.0.lock().unwrap();
        s.visible = true;
        s.main_audio_visible = true;
        s.alt_audio_visible = true;
        let id = s.next();
        s.session = Some(id);
        s.hevc_session_ready = s.hevc_decoder_ready;
        s.output_audio_id = s.next();
        id
    }

    fn open_player(d: &Desktop, role: AudioRole, stream: StreamType, format: AudioStreamBasicDescription, ring_samples: usize) -> (u64, u64, Player, catplay_carplay::audio::RingProducer<i16>) {
        let (producer, ring) = RingBuffer::<i16>::spsc(ring_samples);
        let mut s = d.0.lock().unwrap();
        let id = s.next();
        let output_id = s.output_audio_id;
        let converter = AudioConverter::new(
            AudioSpec::new(format.sample_rate, format.channels_per_frame as u16),
            AudioSpec::new(OUTPUT_RATE, OUTPUT_CHANNELS),
        ).unwrap();
        *s.audio_slot_mut(role) = Some(Audio {
            id,
            _role: role,
            _stream_type: stream,
            audio_type: AudioType::Default,
            format,
            latency: Duration::from_millis(250),
            ring: None,
            playing: false,
            converter,
            #[cfg(test)]
            overflow_converter_resets: 0,
            silent_run_chunks: ALT_PROMPT_HOLD_CHUNKS,
            duplex_stream: None,
        });
        drop(s);
        let mut player = Player { desktop: d.clone(), id };
        player.init(ring, format).unwrap();
        (id, output_id, player, producer)
    }

    #[test]
    fn concurrent_desktops_isolate_same_numeric_ids_and_revocation() {
        let a = Desktop::new();
        let b = Desktop::new();
        let session_a = setup_session(&a);
        let session_b = setup_session(&b);
        // Numeric IDs are intentionally allowed to overlap across receivers.
        assert_eq!(session_a, session_b);
        let setup_screen = |d: &Desktop| {
            let mut s = d.0.lock().unwrap();
            s.configured = true;
            let id = s.next();
            s.screen = Some(id);
            s.reset_video();
            s.video_generation.unwrap()
        };
        let generation_a = setup_screen(&a);
        let generation_b = setup_screen(&b);
        assert_eq!(generation_a, generation_b);
        let (_, audio_a, mut player_a, mut pcm_a) = open_player(&a, AudioRole::Main, StreamType::MainAudio, pcm(48000,2), 16);
        let (_, audio_b, mut player_b, mut pcm_b) = open_player(&b, AudioRole::Main, StreamType::MainAudio, pcm(48000,2), 16);
        assert_eq!(audio_a,audio_b);
        player_a.on_event(AudioPlayerEvent::Start);
        player_b.on_event(AudioPlayerEvent::Start);
        pcm_a.write(&[1,2,3,4]);
        pcm_b.write(&[5,6,7,8]);
        let mut out = [0;4];
        a.read_pcm(audio_a,&mut out);
        assert_eq!(out,[1,2,3,4]);
        b.read_pcm(audio_b,&mut out);
        assert_eq!(out,[5,6,7,8]);
        assert!(a.is_projection_active() && b.is_projection_active());
        a.decoder_failed(generation_a);
        assert!(!a.is_current(generation_a));
        assert!(b.is_current(generation_b));
        let mut receiver_a = Receiver { desktop:a.clone(), id:Some(session_a) };
        receiver_a.stop();
        assert!(!a.is_projection_active());
        assert!(b.is_projection_active() && b.is_current(generation_b));
        pcm_b.write(&[9,10,11,12]);
        a.read_pcm(audio_a,&mut out);
        assert_eq!(out,[0;4]);
        b.read_pcm(audio_b,&mut out);
        assert_eq!(out,[9,10,11,12]);
    }

    #[test]
    fn concurrent_desktops_isolate_video_queue_session_clock_and_input() {
        let a = Desktop::new();
        let b = Desktop::new();
        let base = Instant::now();
        // Each logical receiver keeps its own session clock origin. Here B
        // starts 50 ms after A, so the same PTS maps to a later deadline.
        let setup = |d: &Desktop, origin: Instant| -> u64 {
            let mut s = d.0.lock().unwrap();
            s.visible = true;
            s.configured = true;
            let id = s.next();
            s.screen = Some(id);
            s.reset_video();
            s.origin = origin;
            s.video_generation.unwrap()
        };
        let gen_a = setup(&a, base);
        let gen_b = setup(&b, base + Duration::from_millis(50));
        assert_eq!(gen_a, gen_b, "numeric generations may overlap across instances");
        let push = |d: &Desktop, generation: u64, pts_us: u64| {
            let mut s = d.0.lock().unwrap();
            let epoch = s.ownership_epoch;
            let admitted = s.queue.push(Frame {
                codec: catplay_desktop::VideoCodec::H264,
                ownership_epoch: epoch,
                generation,
                pts_us,
                keyframe: true,
                annex_b: vec![0, 0, 0, 1, 0x65],
            });
            assert!(matches!(admitted, Admission::Accepted));
        };

        // Video queues are per instance: a frame admitted to A is never
        // presented by B, and B's queue is untouched by A's pop.
        push(&a, gen_a, 10_000);
        assert!(b.pop_video().is_none());
        let (deadline_a, frame_a) = a.pop_video().expect("A presents its own frame");
        assert_eq!(frame_a.generation, gen_a);
        assert!(a.pop_video().is_none());

        // The same PTS is scheduled against each instance's own origin.
        push(&b, gen_b, 10_000);
        let (deadline_b, _) = b.pop_video().expect("B presents its own frame");
        assert_eq!(deadline_a, base + Duration::from_millis(10));
        assert_eq!(deadline_b, base + Duration::from_millis(60));

        // Input routing needs an attached AirPlay handle, which this test does
        // not provide. Touch and control isolation is not covered here.

        // A decoder failure on A resets only A's video path.
        push(&b, gen_b, 20_000);
        a.decoder_failed(gen_a);
        assert!(!a.is_current(gen_a));
        assert!(b.is_current(gen_b));
        assert!(b.pop_video().is_some(), "B keeps its queued frame after A fails");
    }

    #[test]
    fn closed_session_never_presents_or_sends_input() {
        let d = Desktop::new();
        assert!(d.pop_video().is_none());
        assert!(!d.is_current(0));
        assert!(!d.send_touch(0, [1, 0, 0, 0, 0]));
        assert!(!d.send_control(0, Action::Select));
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
        let a = Screen { desktop: d.clone(), id: old, config: None, structure: Default::default(), structure_logged: None };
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
    fn multitouch_opt_in_requires_capture_before_info_and_is_session_frozen() {
        use futures::executor::block_on;
        let d = Desktop::new();
        d.request_multitouch(true);
        let id = setup_session(&d);
        let mut r = Receiver { desktop: d.clone(), id: Some(id) };
        let mut info = InfoMessageResponse::default();
        block_on(r.on_info(&mut info));
        assert_eq!(info.hid_devices.iter().find(|d| d.uuid == HID_UUID).unwrap().hid_descriptor.as_ref(), &TouchScreenSingleReport::descriptor(800, 480));
        assert!(!info.displays.last().unwrap().features.contains(DisplayFeature::HIGHFI_TOUCH));
        assert!(d.0.lock().unwrap().lab_input_caps.single_touch);

        d.native_touch_capture_ready(true);
        let mut repeated = InfoMessageResponse::default();
        block_on(r.on_info(&mut repeated));
        assert!(repeated.hid_devices.iter().any(|d| d.uuid == HID_UUID));
        assert!(!d.multitouch_active(0));
        r.stop();

        d.set_negotiated_display(1280, 720, 60);
        let id = setup_session(&d);
        let mut r = Receiver { desktop: d.clone(), id: Some(id) };
        let mut info = InfoMessageResponse::default();
        block_on(r.on_info(&mut info));
        let hid = info.hid_devices.iter().find(|d| d.uuid == MULTI_HID_UUID).unwrap();
        assert_eq!(hid.uuid, MULTI_HID_UUID);
        assert_eq!(hid.display_uuid, info.displays.last().unwrap().uuid);
        assert_eq!(hid.hid_descriptor.as_ref(), &TouchScreenMultiReport::descriptor(1280, 720));
        assert!(info.displays.last().unwrap().features.contains(DisplayFeature::HIGHFI_TOUCH));
        assert!(!d.0.lock().unwrap().lab_input_caps.single_touch);
        let generation = {
            let mut s = d.0.lock().unwrap();
            let screen = s.next();
            s.screen = Some(screen);
            s.configured = true;
            s.reset_video();
            s.video_generation.unwrap()
        };
        assert!(d.multitouch_active(generation));
        assert!(!d.multitouch_active(generation - 1));
        d.request_multitouch(false);
        assert!(d.multitouch_active(generation), "mode cannot change in a live session");
        assert!(d.set_negotiated_display(800, 480, 30));
        let mut repeated = InfoMessageResponse::default();
        block_on(r.on_info(&mut repeated));
        assert_eq!(repeated.hid_devices.iter().find(|d| d.uuid == MULTI_HID_UUID).unwrap().hid_descriptor.as_ref(), &TouchScreenMultiReport::descriptor(1280, 720));
        d.native_touch_capture_ready(false);
        assert!(!d.multitouch_active(generation));
        r.stop();

        let id = setup_session(&d);
        let mut r = Receiver { desktop: d.clone(), id: Some(id) };
        d.native_touch_capture_ready(true);
        let mut info = InfoMessageResponse::default();
        block_on(r.on_info(&mut info));
        assert!(info.hid_devices.iter().any(|d| d.uuid == HID_UUID));
    }

    #[test]
    fn native_touch_capture_loss_releases_active_contacts_while_mode_stays_frozen() {
        let d = Desktop::new();
        let _id = setup_session(&d);
        let generation = {
            let mut s = d.0.lock().unwrap();
            s.multi_advertised = true;
            s.capture_ready = true;
            s.configured = true;
            s.screen = Some(1);
            s.reset_video();
            let generation = s.video_generation.unwrap();
            s.last_touch = Some(LastTouch::Multi(TouchScreenMultiReport([
                TouchContact { down: true, x: 10, y: 20 },
                TouchContact { down: true, x: 30, y: 40 },
            ]).to_bytes()));
            generation
        };
        assert!(d.multitouch_active(generation));

        d.native_touch_capture_ready(false);

        let s = d.0.lock().unwrap();
        assert!(!s.capture_ready, "capture readiness must be cleared");
        assert!(s.multi_advertised, "session mode must remain frozen");
        assert!(s.last_touch.is_none(), "active contacts must be released");
        drop(s);
        assert!(!d.multitouch_active(generation));
    }

    #[test]
    fn multitouch_rejects_invalid_ids_bits_and_coordinates() {
        let good = TouchScreenMultiReport([
            TouchContact { down: true, x: 800, y: 480 },
            TouchContact { down: false, x: 0, y: 0 },
        ]).to_bytes();
        assert!(valid_multi_report(&good, 800, 480));
        for (offset, byte) in [(0, 1), (6, 0), (1, 2), (7, 2), (3, 4), (11, 2)] {
            let mut bad = good;
            bad[offset] = byte;
            assert!(!valid_multi_report(&bad, 800, 480));
        }
        assert!(!Desktop::new().send_multitouch(0, good));
    }

    #[test]
    fn initial_appearance_frozen_until_reconnect() {
        use futures::executor::block_on;
        let d = Desktop::new();
        let id = setup_session(&d);
        let mut r = Receiver { desktop: d.clone(), id: Some(id) };
        let mut info = InfoMessageResponse::default();
        block_on(r.on_info(&mut info));
        assert!(info.night_mode.is_none());
        let mut settings = catplay_desktop::settings::DesktopSettings::default();
        settings.initial_night_mode = Some(true);
        assert!(d.apply_desktop_settings(&settings));
        let mut repeated = InfoMessageResponse::default();
        block_on(r.on_info(&mut repeated));
        assert!(repeated.night_mode.is_none());
        assert!(d.reconnect_required());
        r.stop();
        let id = setup_session(&d);
        let mut r = Receiver { desktop: d.clone(), id: Some(id) };
        let mut next = InfoMessageResponse::default();
        block_on(r.on_info(&mut next));
        assert_eq!(next.night_mode.as_ref().map(|v| **v), Some(true));
        settings.initial_night_mode = Some(false);
        assert!(d.apply_desktop_settings(&settings));
        settings.initial_night_mode = Some(true);
        assert!(!d.apply_desktop_settings(&settings));
    }

    #[test]
    fn driver_side_advertised_only_on_new_session() {
        use futures::executor::block_on;
        let d = Desktop::new();
        let id = setup_session(&d);
        let mut r = Receiver { desktop: d.clone(), id: Some(id) };
        let mut info = InfoMessageResponse::default();
        block_on(r.on_info(&mut info));
        assert!(!*info.right_hand_drive);
        let mut settings = catplay_desktop::settings::DesktopSettings::default();
        settings.right_hand_drive = true;
        assert!(d.apply_desktop_settings(&settings));
        assert!(d.reconnect_required());
        let mut repeated = InfoMessageResponse::default();
        block_on(r.on_info(&mut repeated));
        assert!(!*repeated.right_hand_drive);
        assert!(d.set_negotiated_display(1280, 720, 60));
        r.stop();
        let id = setup_session(&d);
        let mut r = Receiver { desktop: d.clone(), id: Some(id) };
        let mut next = InfoMessageResponse::default();
        block_on(r.on_info(&mut next));
        assert!(*next.right_hand_drive);
        assert_eq!(next.displays.last().unwrap().width_pixels, 1280);
        assert!(!d.reconnect_required());
    }

    #[test]
    fn combined_vehicle_settings_survive_geometry_change_and_partial_revert() {
        use futures::executor::block_on;
        let d = Desktop::new();
        let id = setup_session(&d);
        let mut r = Receiver { desktop: d.clone(), id: Some(id) };
        let mut settings = catplay_desktop::settings::DesktopSettings::default();
        settings.right_hand_drive = true;
        settings.initial_night_mode = Some(true);
        assert!(d.apply_desktop_settings(&settings));
        settings.initial_night_mode = None;
        assert!(d.apply_desktop_settings(&settings)); // driver side still pending
        settings.initial_night_mode = Some(false);
        assert!(d.apply_desktop_settings(&settings));
        assert!(d.set_negotiated_display(1280, 720, 60));
        let mut current = InfoMessageResponse::default();
        block_on(r.on_info(&mut current));
        assert!(!*current.right_hand_drive);
        assert!(current.night_mode.is_none());
        r.stop();
        let id = setup_session(&d);
        let mut r = Receiver { desktop: d.clone(), id: Some(id) };
        let mut next = InfoMessageResponse::default();
        block_on(r.on_info(&mut next));
        assert!(*next.right_hand_drive);
        assert_eq!(next.night_mode.as_ref().map(|v| **v), Some(false));
        assert_eq!(next.displays.last().unwrap().width_pixels, 1280);
        assert!(!d.reconnect_required());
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
        assert_eq!(info.hid_devices.len(), 3);
        let [knob, media] = control_devices();
        assert_eq!(info.hid_devices[1].uuid, knob.uuid);
        assert_eq!(info.hid_devices[2].uuid, media.uuid);
        assert_eq!(&info.hid_devices[1].hid_descriptor[..], &KnobReport::descriptor());
        assert_eq!(&info.hid_devices[2].hid_descriptor[..], &MediaButtonsReport::descriptor());
        let hid = &info.hid_devices[0];
        assert!(hid.hid_descriptor.windows(2).any(|w| w == 1280u16.to_le_bytes()));
        assert!(hid.hid_descriptor.windows(2).any(|w| w == 720u16.to_le_bytes()));

        let changed = d.set_negotiated_display(1920, 1080, 60);
        assert!(changed, "active session requires explicit reconnect");
        assert!(d.reconnect_required());
        // Active display remains stable until reconnect/close.
        assert_eq!(d.display_size(), (1280, 720));
        assert_eq!(d.active_display(), None, "not yet confirmed by an active screen");
        assert!(!d.set_negotiated_display(1280, 720, 60), "reverting to the active geometry cancels pending settings");
        assert!(!d.reconnect_required());
        assert!(d.set_negotiated_display(800, 480, 30));
        r.stop();
        assert_eq!(d.display_size(), (800, 480));
        assert_eq!(d.active_display(), None, "disconnect is not an active confirmation");
    }

    #[test]
    fn overflow_recovery_skips_stale_timeline_and_keeps_latest_pcm() {
        for (role, stream, channels) in [
            (AudioRole::Main, StreamType::MainAudio, 2),
            (AudioRole::Alt, StreamType::AltAudio, 1),
        ] {
            let d = Desktop::new();
            setup_session(&d);
            let (_, out_id, mut player, mut producer) =
                open_player(&d, role, stream, pcm(48000, channels), 256);
            player.on_event(AudioPlayerEvent::Start);
            let capacity = producer.capacity();
            let mut out = [0i16; 4];
            producer.write(&vec![1200; 8 * channels as usize]);
            d.read_pcm(out_id, &mut out);
            assert_eq!(out, [1200; 4]);
            let before = d.0.lock().unwrap().telemetry_snapshot();
            assert_eq!(before.main_recovery_skipped_samples, 0);
            assert_eq!(before.alt_recovery_skipped_samples, 0);
            {
                let s = d.0.lock().unwrap();
                assert_eq!(s.audio_slot(role).as_ref().unwrap().overflow_converter_resets, 0);
            }

            // Large timestamp gap followed by intact current audio. A normal
            // read would spend callbacks emitting silence on the old timeline.
            producer.advance_timeline(capacity * 3);
            producer.write(&vec![2300; capacity]);
            d.read_pcm(out_id, &mut out);
            assert_eq!(out, [2300; 4]);
            let after = d.0.lock().unwrap().telemetry_snapshot();
            let skipped = match role {
                AudioRole::Main => after.main_recovery_skipped_samples,
                AudioRole::Alt => after.alt_recovery_skipped_samples,
            };
            assert!(skipped >= (capacity * 3) as u64);
            assert_eq!(skipped % u64::from(channels), 0);
            {
                let s = d.0.lock().unwrap();
                assert_eq!(s.audio_slot(role).as_ref().unwrap().overflow_converter_resets, 1);
            }
            let readable = match role {
                AudioRole::Main => after.main_ring_readable_samples,
                AudioRole::Alt => after.alt_ring_readable_samples,
            };
            assert!(readable <= (capacity / 2) as u64);
            d.read_pcm(out_id, &mut out);
            let final_snapshot = d.0.lock().unwrap().telemetry_snapshot();
            assert_eq!(final_snapshot.main_recovery_skipped_samples, after.main_recovery_skipped_samples);
            assert_eq!(final_snapshot.alt_recovery_skipped_samples, after.alt_recovery_skipped_samples);
        }
    }

    #[test]
    fn healthy_reads_preserve_timeline_and_do_not_recover_or_reset() {
        let d = Desktop::new();
        setup_session(&d);
        let (_, out_id, mut player, mut producer) =
            open_player(&d, AudioRole::Main, StreamType::MainAudio, pcm(48000, 2), 4096);
        player.on_event(AudioPlayerEvent::Start);
        let frames = (0..1024).flat_map(|n| [n as i16, -(n as i16)]).collect::<Vec<_>>();
        producer.write(&frames);
        let timeline_before = producer.stat();
        let mut out = [0i16; 128];
        for _ in 0..4 {
            d.read_pcm(out_id, &mut out);
            assert!(out.iter().any(|&sample| sample != 0));
        }
        let timeline_after = producer.stat();
        let s = d.0.lock().unwrap();
        let snapshot = s.telemetry_snapshot();
        assert_eq!(snapshot.main_recovery_skipped_samples, 0);
        assert_eq!(snapshot.alt_recovery_skipped_samples, 0);
        assert_eq!(s.main_audio.as_ref().unwrap().overflow_converter_resets, 0);
        assert_eq!(timeline_after.overflow, timeline_before.overflow);
        assert_eq!(timeline_after.readable, timeline_before.readable - 4 * out.len());
    }

    #[test]
    fn negotiated_latency_binds_overflow_retention_target() {
        let d = Desktop::new();
        setup_session(&d);
        let (_, out_id, mut player, mut producer) = open_player(
            &d, AudioRole::Main, StreamType::MainAudio, pcm(48000, 2), 96_000,
        );
        player.on_event(AudioPlayerEvent::Start);
        let latency = Duration::from_millis(32);
        d.0.lock().unwrap().main_audio.as_mut().unwrap().latency = latency;
        let capacity = producer.capacity();
        producer.advance_timeline(capacity * 3);
        producer.write(&vec![2300; capacity]);
        let mut out = [0i16; 4];
        d.read_pcm(out_id, &mut out);
        let s = d.0.lock().unwrap();
        let snapshot = s.telemetry_snapshot();
        let latency_target_frames = (48_000u128 * latency.as_millis().clamp(32, 2000))
            .div_ceil(1000) as usize;
        assert!(latency_target_frames < capacity / 2 / 2, "fixture must make latency the binding limit");
        let skipped = snapshot.main_recovery_skipped_samples as usize;
        // Timeline backlog is advance(3 * capacity) + write(capacity): the
        // ring's `readable` is written-consumed timeline length (4 * capacity
        // here), not physical capacity. Recovery skips all but the latency
        // target of that backlog.
        assert_eq!(skipped, capacity * 4 - latency_target_frames * 2);
        assert_eq!(skipped % 2, 0);
        assert_eq!(s.main_audio.as_ref().unwrap().overflow_converter_resets, 1);
    }

    #[test]
    fn ownership_drain_discards_full_overflowed_timeline() {
        let (mut producer, mut ring) = RingBuffer::<i16>::spsc(256);
        let capacity = producer.capacity();
        producer.advance_timeline(capacity * 3);
        producer.write(&vec![1; capacity]);
        assert!(ring.stat().overflow > 0);
        drain_ring(Some(&mut ring));
        assert_eq!(ring.stat().readable, 0);
        assert_eq!(ring.stat().overflow, 0);
        producer.write(&[4, 5]);
        let mut out = [0; 2];
        assert!(ring.read(&mut out).is_ok());
        assert_eq!(out, [4, 5]);
    }

    #[test]
    fn speaker_focus_loss_and_regain_discard_overflowed_backlog_without_stale_audio() {
        let d = Desktop::new();
        setup_session(&d);
        let (_, out_id, mut player, mut producer) =
            open_player(&d, AudioRole::Main, StreamType::MainAudio, pcm(48000, 2), 256);
        player.on_event(AudioPlayerEvent::Start);
        let capacity = producer.capacity();
        let stat = |d: &Desktop| {
            d.0.lock().unwrap().main_audio.as_mut().unwrap().ring.as_mut().unwrap().stat()
        };
        // Backlog larger than one ring capacity: a large timeline gap, then a
        // full ring of stale PCM. Only `capacity` samples are physically
        // readable; the overwritten remainder is the overflow timeline.
        producer.advance_timeline(capacity * 3);
        producer.write(&vec![1111; capacity]);
        let st = stat(&d);
        assert!(st.overflow > 0);
        assert!(
            st.overflow + st.readable > capacity,
            "backlog must exceed one ring capacity: {st:?}"
        );

        // Focus/ownership loss discards the whole overflowed backlog, not
        // just one capacity of readable samples.
        d.set_speaker_output_owned(false);
        assert_eq!(stat(&d).readable, 0);
        assert_eq!(stat(&d).overflow, 0);
        let mut out = [9i16; 4];
        d.read_pcm(out_id, &mut out);
        assert_eq!(out, [0; 4]);

        // The producer keeps writing while focus is lost, again overflowing
        // the ring. Regain must not replay any of that stale audio either.
        producer.advance_timeline(capacity * 2);
        producer.write(&vec![2222; capacity]);
        assert!(stat(&d).overflow > 0);
        d.set_speaker_output_owned(true);
        assert_eq!(stat(&d).readable, 0);
        assert_eq!(stat(&d).overflow, 0);

        // The first post-regain audio is exactly the fresh, frame-aligned
        // PCM: distinct L/R values prove no stale samples and no shift.
        producer.write(&[4000, -4000, 4001, -4001]);
        d.read_pcm(out_id, &mut out);
        assert_eq!(out, [4000, -4000, 4001, -4001]);
        // The purge path is not overflow recovery: nothing was skipped by it.
        assert_eq!(
            d.0.lock().unwrap().telemetry_snapshot().main_recovery_skipped_samples,
            0
        );
        player.on_event(AudioPlayerEvent::Stop);
    }

    #[test]
    fn actual_pcm_ring_lifecycle_and_stale_callback() {
        let d = Desktop::new();
        let _session = setup_session(&d);
        let format = pcm(48000, 2);
        let (stream_id, out_id, mut player, mut producer) = open_player(&d, AudioRole::Main, StreamType::MainAudio, format, 16);
        producer.write(&[1, 2, 3, 4]);
        producer.advance_timeline(2);
        producer.write(&[5, 6]);
        let mut out = [9; 4];
        d.read_pcm(out_id, &mut out);
        assert_eq!(out, [0; 4]); // not playing
        player.on_event(AudioPlayerEvent::Start);
        d.read_pcm(stream_id, &mut out); // stale/wrong id
        assert_eq!(out, [0; 4]);
        d.read_pcm(out_id, &mut out);
        assert_eq!(out, [1, 2, 3, 4]);
        player.on_event(AudioPlayerEvent::Pause);
        d.read_pcm(out_id, &mut out);
        assert_eq!(out, [0; 4]);
        player.on_event(AudioPlayerEvent::Start);
        d.read_pcm(out_id, &mut out);
        assert_eq!(out, [0, 0, 5, 6]);
        player.on_event(AudioPlayerEvent::Stop);
        assert!(d.audio_format().is_none());
        d.read_pcm(out_id, &mut out);
        assert_eq!(out, [0; 4]);
    }

    #[test]
    fn diagnostics_distinguish_pcm_short_reads_and_contention_from_idle() {
        let d = Desktop::new();
        setup_session(&d);
        let (_, out_id, mut player, mut producer) = open_player(
            &d, AudioRole::Main, StreamType::MainAudio, pcm(48000, 2), 16,
        );
        let mut out = [0; 4];
        d.read_pcm(out_id, &mut out);
        assert_eq!(d.diagnostics().unwrap().main_pcm_short_frames, 0);
        player.on_event(AudioPlayerEvent::Start);
        producer.write(&[1, 2, 3, 4]);
        d.read_pcm(out_id, &mut out);
        assert_eq!(out, [1, 2, 3, 4]);
        assert_eq!(d.diagnostics().unwrap().main_pcm_short_frames, 0);
        d.read_pcm(out_id, &mut out);
        assert_eq!(out, [0; 4]);
        assert_eq!(d.diagnostics().unwrap().main_pcm_short_frames, 2);
        {
            let _guard = d.0.lock().unwrap();
            assert!(d.diagnostics().is_none());
            d.read_pcm(out_id, &mut out);
        }
        let snapshot = d.diagnostics().unwrap();
        assert_eq!(snapshot.pcm_lock_misses, 1);
        assert_eq!(snapshot.main_pcm_short_frames, 2);
        assert_eq!(snapshot.alt_pcm_short_frames, 0);
    }

    #[test]
    fn simultaneous_main_and_alt_mix_with_ducking_and_isolation() {
        let d = Desktop::new();
        let _session = setup_session(&d);
        let format = pcm(48000, 2);
        let (_main_id, out_id, mut main, mut main_prod) = open_player(&d, AudioRole::Main, StreamType::MainAudio, format, 256);
        let (_alt_id, _, mut alt, mut alt_prod) = open_player(&d, AudioRole::Alt, StreamType::AltAudio, format, 256);
        main.on_event(AudioPlayerEvent::Start);
        alt.on_event(AudioPlayerEvent::Start);
        // 4 frames stereo
        main_prod.write(&[1000, -1000, 2000, -2000, 1000, -1000, 2000, -2000]);
        alt_prod.write(&[100, -100, 200, -200, 100, -100, 200, -200]);
        let mut out = [0i16; 8];
        d.read_pcm(out_id, &mut out);
        // Ducking policy: alt prompt active => main ducked -6dB, alt full scale.
        let main0 = (1000i32 * MAIN_DUCKED_GAIN_Q15 + 16384) / 32768;
        let main0n = (-1000i32 * MAIN_DUCKED_GAIN_Q15 + 16384) / 32768;
        let alt0 = 100i32;
        assert_eq!(out[0] as i32, main0 + alt0);
        // Signed integer rounding toward zero in gain; allow converter exactness.
        assert!((out[1] as i32 - (main0n - alt0)).abs() <= 1);

        // Alt alone is not permanently attenuated.
        main.on_event(AudioPlayerEvent::Pause);
        main_prod.write(&[0; 8]);
        alt_prod.write(&[500, -500, 500, -500, 500, -500, 500, -500]);
        let mut out_alt = [0i16; 8];
        d.read_pcm(out_id, &mut out_alt);
        assert_eq!(out_alt[0], 500);

        // Stop alt - main continues unaffected at full scale when alone.
        alt.on_event(AudioPlayerEvent::Stop);
        main.on_event(AudioPlayerEvent::Start);
        // Drain zeros queued while paused.
        let mut drain = [0i16; 8];
        d.read_pcm(out_id, &mut drain);
        main_prod.write(&[3000, -3000, 4000, -4000, 3000, -3000, 4000, -4000]);
        let mut out2 = [0i16; 8];
        d.read_pcm(out_id, &mut out2);
        assert_eq!(out2[0], 3000);
        assert!(d.audio_format().is_some());
    }

    #[test]
    fn stale_audio_drop_and_events_do_not_affect_replacement() {
        let d = Desktop::new();
        let _session = setup_session(&d);
        let format = pcm(48000, 2);
        let (_id1, out_id, mut p1, mut prod1) = open_player(&d, AudioRole::Main, StreamType::MainAudio, format, 32);
        p1.on_event(AudioPlayerEvent::Start);
        prod1.write(&[1, 1, 1, 1]);
        // Replace main audio with a new stream
        let (_id2, _, mut p2, mut prod2) = open_player(&d, AudioRole::Main, StreamType::MainAudio, format, 32);
        p2.on_event(AudioPlayerEvent::Start);
        prod2.write(&[9, 9, 9, 9]);
        // Stale player stop/drop must not clear replacement
        p1.on_event(AudioPlayerEvent::Stop);
        drop(p1);
        let mut out = [0i16; 4];
        d.read_pcm(out_id, &mut out);
        assert_eq!(out, [9, 9, 9, 9]);
        p2.on_event(AudioPlayerEvent::Stop);
    }

    #[test]
    fn contention_returns_silence_without_consuming() {
        let d = Desktop::new();
        let _session = setup_session(&d);
        let format = pcm(48000, 2);
        let (_id, out_id, mut p, mut prod) = open_player(&d, AudioRole::Main, StreamType::MainAudio, format, 32);
        p.on_event(AudioPlayerEvent::Start);
        prod.write(&[7, 7, 7, 7]);
        let guard = d.0.lock().unwrap();
        let mut out = [1i16; 4];
        d.read_pcm(out_id, &mut out);
        assert_eq!(out, [0, 0, 0, 0]);
        drop(guard);
        let mut out2 = [0i16; 4];
        d.read_pcm(out_id, &mut out2);
        assert_eq!(out2, [7, 7, 7, 7]);
    }

    #[test]
    fn saturating_mix_clips() {
        let d = Desktop::new();
        let _session = setup_session(&d);
        let format = pcm(48000, 2);
        let (_m, out_id, mut main, mut main_prod) = open_player(&d, AudioRole::Main, StreamType::MainAudio, format, 16);
        let (_a, _, mut alt, mut alt_prod) = open_player(&d, AudioRole::Alt, StreamType::AltAudio, format, 16);
        main.on_event(AudioPlayerEvent::Start);
        alt.on_event(AudioPlayerEvent::Start);
        main_prod.write(&[30000, -30000]);
        alt_prod.write(&[30000, -30000]);
        let mut out = [0i16; 2];
        d.read_pcm(out_id, &mut out);
        assert_eq!(out[0], i16::MAX);
        assert_eq!(out[1], i16::MIN);
    }

    #[test]
    fn normalizes_rate_and_channels_to_stable_output() {
        let d = Desktop::new();
        let _session = setup_session(&d);
        // 48kHz mono -> 48kHz stereo same-rate channel normalization is deterministic.
        let format = pcm(48000, 1);
        let (_id, out_id, mut p, mut prod) = open_player(&d, AudioRole::Main, StreamType::MainAudio, format, 256);
        p.on_event(AudioPlayerEvent::Start);
        let src: Vec<i16> = (0..64).map(|i| (i * 10) as i16).collect();
        prod.write(&src);
        let mut out = [0i16; 128]; // 64 frames stereo
        d.read_pcm(out_id, &mut out);
        for f in 0..64 {
            assert_eq!(out[f * 2], out[f * 2 + 1]);
            assert_eq!(out[f * 2], (f * 10) as i16);
        }
    }

    #[test]
    fn rate_conversion_smoke_produces_bounded_stereo_output() {
        let d = Desktop::new();
        let _session = setup_session(&d);
        // 24kHz mono -> 48kHz stereo through shared #463 converter seam.
        let format = pcm(24000, 1);
        let (_id, out_id, mut p, mut prod) = open_player(&d, AudioRole::Main, StreamType::MainAudio, format, 4096);
        p.on_event(AudioPlayerEvent::Start);
        let src: Vec<i16> = (0..2048).map(|i| ((i as f32 * 0.1).sin() * 10000.0) as i16).collect();
        prod.write(&src);
        let mut out = [0i16; 1024]; // 512 frames stereo
        d.read_pcm(out_id, &mut out);
        for f in 0..512 {
            assert_eq!(out[f * 2], out[f * 2 + 1]);
        }
    }

    #[test]
    fn open_audio_rejects_duplex_and_accepts_main_alt_concurrently() {
        use futures::executor::block_on;
        let d = Desktop::new();
        let id = {
            let mut s = d.0.lock().unwrap();
            let id = s.next();
            s.session = Some(id);
            s.visible = true;
            s.main_audio_visible = true;
            s.alt_audio_visible = true;
            s.output_audio_id = s.next();
            id
        };
        let mut r = Receiver { desktop: d.clone(), id: Some(id) };
        let fmt = pcm(48000, 2);
        let err = block_on(r.open_audio(Duration::ZERO, StreamType::MainAudio, AudioType::Default, AudioFormat::PCM_48000_STEREO, fmt, true));
        assert!(matches!(err, Err(RtspError::NotSupported)));
        let _main = block_on(r.open_audio(Duration::ZERO, StreamType::MainAudio, AudioType::Default, AudioFormat::PCM_48000_STEREO, fmt, false)).unwrap();
        let _alt = block_on(r.open_audio(Duration::ZERO, StreamType::AltAudio, AudioType::Default, AudioFormat::PCM_48000_STEREO, fmt, false)).unwrap();
        let conflict = block_on(r.open_audio(Duration::ZERO, StreamType::MainAudio, AudioType::Default, AudioFormat::PCM_48000_STEREO, fmt, false));
        assert!(matches!(conflict, Err(RtspError::StreamConflict(StreamType::MainAudio))));
    }

    #[test]
    fn session_lifecycle_rotates_output_id_and_blocks_stale_callback() {
        use futures::executor::block_on;
        let d = Desktop::new();
        let mut r = d.sink();
        let fmt = pcm(48000, 2);

        // Session 1: real open/init/start lifecycle through Receiver/Desktop.
        let out1 = {
            let mut s = d.0.lock().unwrap();
            s.close();
            let id = s.next();
            s.session = Some(id);
            r.id = Some(id);
            s.visible = true;
            s.main_audio_visible = true;
            s.alt_audio_visible = true;
            s.origin = Instant::now();
            s.output_audio_id
        };
        let mut p = block_on(r.open_audio(
            Duration::ZERO,
            StreamType::MainAudio,
            AudioType::Default,
            AudioFormat::PCM_48000_STEREO,
            fmt,
            false,
        ))
        .unwrap();
        let (mut prod, ring) = RingBuffer::<i16>::spsc(64);
        p.init(ring, fmt).unwrap();
        p.on_event(AudioPlayerEvent::Start);
        prod.write(&[100, -100, 100, -100]);
        let (fmt_id, _) = d.audio_format().unwrap();
        assert_ne!(fmt_id, out1, "first audio open should rotate last-stream-replacement id");
        let mut out = [0i16; 4];
        d.read_pcm(fmt_id, &mut out);
        assert_ne!(out, [0; 4]);

        // Close/reopen session boundary: output id must rotate; stale callback silent.
        {
            let mut s = d.0.lock().unwrap();
            s.close();
            let id = s.next();
            s.session = Some(id);
            r.id = Some(id);
            s.visible = true;
            s.main_audio_visible = true;
            s.alt_audio_visible = true;
            s.origin = Instant::now();
        }
        assert_eq!(d.audio_format().map(|(id, _)| id), None);
        let mut stale = [7i16; 8];
        d.read_pcm(out1, &mut stale);
        assert_eq!(stale, [0; 8]);

        let mut p2 = block_on(r.open_audio(
            Duration::ZERO,
            StreamType::MainAudio,
            AudioType::Default,
            AudioFormat::PCM_48000_STEREO,
            fmt,
            false,
        ))
        .unwrap();
        let (_prod2, ring2) = RingBuffer::<i16>::spsc(64);
        p2.init(ring2, fmt).unwrap();
        let (fmt_id2, _) = d.audio_format().unwrap();
        assert_ne!(fmt_id2, out1);
    }

    #[test]
    fn alt_independent_of_main_ownership_and_no_stale_replay() {
        use catplay_carplay::modes::{ResourceState, SpeechMode, SpeechState};
        use futures::executor::block_on;
        let d = Desktop::new();
        let mut r = d.sink();
        {
            let mut s = d.0.lock().unwrap();
            s.close();
            let id = s.next();
            s.session = Some(id);
            r.id = Some(id);
            s.visible = true;
            s.main_audio_visible = true;
            s.alt_audio_visible = false;
            s.origin = Instant::now();
        }
        let fmt = pcm(48000, 2);
        let mut main = block_on(r.open_audio(Duration::ZERO, StreamType::MainAudio, AudioType::Default, AudioFormat::PCM_48000_STEREO, fmt, false)).unwrap();
        let mut alt = block_on(r.open_audio(Duration::ZERO, StreamType::AltAudio, AudioType::Default, AudioFormat::PCM_48000_STEREO, fmt, false)).unwrap();
        let (mut main_prod, main_ring) = RingBuffer::<i16>::spsc(256);
        let (mut alt_prod, alt_ring) = RingBuffer::<i16>::spsc(256);
        main.init(main_ring, fmt).unwrap();
        alt.init(alt_ring, fmt).unwrap();
        main.on_event(AudioPlayerEvent::Start);
        alt.on_event(AudioPlayerEvent::Start);
        let out_id = d.audio_format().unwrap().0;

        // Accessory owns main audio, controller owns turn_by_turn/nav prompt: alt must play.
        let mut modes = AirPlayModeState::default();
        modes.main_audio = ResourceState::AccessoryHas;
        modes.turn_by_turn = EntityEnum::Controller;
        block_on(r.on_modes(&modes));
        main_prod.write(&[1000, -1000, 1000, -1000, 1000, -1000, 1000, -1000]);
        alt_prod.write(&[200, -200, 200, -200, 200, -200, 200, -200]);
        let mut out = [0i16; 8];
        d.read_pcm(out_id, &mut out);
        assert_eq!(out[0], 200, "main accessory-owned should be gated; alt should play");

        // Return to controller-owned main without stale replay of old main samples.
        modes.main_audio = ResourceState::ControllerHas;
        modes.turn_by_turn = EntityEnum::None;
        modes.speech = SpeechState { entity: EntityEnum::None, mode: SpeechMode::None };
        // Queue stale main data while main was hidden.
        main_prod.write(&[3000, -3000, 3000, -3000]);
        block_on(r.on_modes(&modes));
        let mut out2 = [0i16; 4];
        d.read_pcm(out_id, &mut out2);
        // Stale replay should be drained/reset; no 3000 leak.
        assert_ne!(out2[0], 3000);
    }

    #[test]
    fn idle_alt_stream_does_not_duck_main_then_prompt_restarts() {
        let d = Desktop::new();
        let _session = setup_session(&d);
        let format = pcm(48000, 2);
        let (_main_id, out_id, mut main, mut main_prod) = open_player(&d, AudioRole::Main, StreamType::MainAudio, format, 4096);
        let (_alt_id, _, mut alt, mut alt_prod) = open_player(&d, AudioRole::Alt, StreamType::AltAudio, format, 4096);
        main.on_event(AudioPlayerEvent::Start);
        alt.on_event(AudioPlayerEvent::Start);
        // Long idle alt stream: playing but no ring data.
        for _ in 0..40 {
            main_prod.write(&[1000, -1000, 1000, -1000, 1000, -1000, 1000, -1000]);
            let mut out = [0i16; 8];
            d.read_pcm(out_id, &mut out);
            if out[0] == 1000 {
                // reached unducked state
                break;
            }
        }
        main_prod.write(&[1000, -1000, 1000, -1000, 1000, -1000, 1000, -1000]);
        let mut unducked = [0i16; 8];
        d.read_pcm(out_id, &mut unducked);
        assert_eq!(unducked[0], 1000, "idle alt stream should not permanently duck main");

        // Prompt restart: alt gets data and should duck main again.
        alt_prod.write(&[200, -200, 200, -200, 200, -200, 200, -200]);
        main_prod.write(&[1000, -1000, 1000, -1000, 1000, -1000, 1000, -1000]);
        let mut ducked = [0i16; 8];
        d.read_pcm(out_id, &mut ducked);
        let expected_main = (1000i32 * MAIN_DUCKED_GAIN_Q15 + 16384) / 32768;
        assert_eq!(ducked[0] as i32, expected_main + 200);
    }

    #[test]
    fn carry_accounting_does_not_overread_ring() {
        let d = Desktop::new();
        let _session = setup_session(&d);
        // 24kHz mono -> 48kHz stereo with 512 dst frames: ~256 new src frames/call.
        // Without carry accounting, first calls over-read by taps+2, draining early.
        let format = pcm(24000, 1);
        let (_id, out_id, mut p, mut prod) = open_player(&d, AudioRole::Main, StreamType::MainAudio, format, 16384);
        p.on_event(AudioPlayerEvent::Start);
        let src: Vec<i16> = (0..4096).map(|i| ((i % 200) as i16 - 100) * 100).collect();
        prod.write(&src);
        let mut nonzero_chunks = 0usize;
        for _ in 0..10 {
            let mut out = [0i16; 1024]; // 512 dst frames stereo
            d.read_pcm(out_id, &mut out);
            if out.iter().any(|&v| v != 0) {
                nonzero_chunks += 1;
            }
        }
        // Correct carry accounting should keep producing through most of these reads.
        assert!(nonzero_chunks >= 8, "carry accounting over-read ring into silence: {nonzero_chunks}");
    }

    #[test]
    fn audio_valid_contention_is_not_revocation() {
        let d = Desktop::new();
        setup_session(&d);
        let (_, id, mut player, mut producer) = open_player(&d, AudioRole::Main, StreamType::MainAudio, pcm(48000, 2), 1024);
        player.on_event(AudioPlayerEvent::Start);
        producer.write(&[1, 2, 3, 4]);
        assert!(PresentationSource::audio_valid(&d, id));
        let readable = || d.0.lock().unwrap().main_audio.as_mut().unwrap().ring.as_mut().unwrap().stat().readable;
        let before = readable();
        let guard = d.0.lock().unwrap();
        assert!(PresentationSource::audio_valid(&d, id), "lock contention looked like revocation");
        let mut out = [9i16; 4];
        let epoch = d.audio_epoch(id);
        assert!(!PresentationSource::read_pcm_epoch(&d, id, epoch, &mut out));
        assert_eq!(out, [0; 4]);
        drop(guard);
        assert_eq!(readable(), before, "contention consumed queued PCM");
        assert!(PresentationSource::audio_valid(&d, id));
        // Contention is not revocation; actual independent permission loss is.
        d.set_speaker_output_owned(false);
        assert!(!PresentationSource::audio_valid(&d, id));
    }

    #[test]
    fn disabled_microphone_removes_all_advertised_input_capabilities() {
        use catplay_carplay::carplay_rx::sink::AirPlayReceiver;
        use futures::executor::block_on;
        for enabled in [false, true] {
            let d = if enabled {
                Desktop::with_microphone_source(MicrophonePermission::grant_user_consent(), || {
                    (MicrophoneConfig::default(), catplay_desktop_mic::SyntheticMicrophoneSource::new())
                })
            } else { Desktop::new() };
            d.0.lock().unwrap().session = Some(1);
            let mut receiver = Receiver { desktop: d.clone(), id: Some(1) };
            let mut info = InfoMessageResponse::default();
            AirPlayReceiver::setup_audio_defaults(&mut info);
            let outputs = info.audio_formats.iter().map(|f| f.audio_output_formats).collect::<Vec<_>>();
            block_on(receiver.on_info(&mut info));
            assert_eq!(info.audio_formats.iter().any(|f| f.audio_input_formats.is_some()), enabled);
            assert_eq!(info.audio_latencies.iter().any(|l| l.input_latency_micros.is_some()), enabled);
            assert_eq!(info.audio_formats.iter().map(|f| f.audio_output_formats).collect::<Vec<_>>(), outputs);
            d.set_microphone_enabled(false).unwrap();
            assert!(!d.microphone_enabled());
        }
    }

    /// Main and alt players started on one session. Modes are applied before
    /// any PCM is written, because visibility changes drain both rings.
    struct ActivityFixture {
        d: Desktop,
        out_id: u64,
        // Receiver stays alive: dropping it stops the session and rotates the output id.
        _receiver: Receiver,
        // Players stay alive for the test: dropping them would close their audio slots.
        _main: Player,
        _alt: Player,
        main_prod: catplay_carplay::audio::RingProducer<i16>,
        alt_prod: catplay_carplay::audio::RingProducer<i16>,
    }

    fn activity_fixture(modes: &AirPlayModeState) -> ActivityFixture {
        activity_fixture_at_rate(modes, 48000)
    }

    /// Like `activity_fixture`, with both streams at `rate` (resampled when not 48 kHz).
    fn activity_fixture_at_rate(modes: &AirPlayModeState, rate: u32) -> ActivityFixture {
        use futures::executor::block_on;
        let d = Desktop::new();
        let id = setup_session(&d);
        {
            // The speaker grant needs a configured screen, as in `setup_screen` above.
            let mut s = d.0.lock().unwrap();
            s.configured = true;
            let screen = s.next();
            s.screen = Some(screen);
            s.reset_video();
        }
        let format = pcm(rate, 2);
        let (_, out_id, mut main, main_prod) = open_player(&d, AudioRole::Main, StreamType::MainAudio, format, 4096);
        let (_, _, mut alt, alt_prod) = open_player(&d, AudioRole::Alt, StreamType::AltAudio, format, 4096);
        main.on_event(AudioPlayerEvent::Start);
        alt.on_event(AudioPlayerEvent::Start);
        let mut r = Receiver { desktop: d.clone(), id: Some(id) };
        block_on(r.on_modes(modes));
        ActivityFixture { d, out_id, _receiver: r, _main: main, _alt: alt, main_prod, alt_prod }
    }

    fn read_activity(f: &ActivityFixture, out: &mut [i16]) -> Option<Activity> {
        let epoch = f.d.audio_epoch(f.out_id);
        f.d.read_pcm_epoch_activity(f.out_id, epoch, out)
    }

    fn set_main_audio_type(f: &ActivityFixture, audio_type: AudioType) {
        f.d.0.lock().unwrap().main_audio.as_mut().unwrap().audio_type = audio_type;
    }

    fn main_controlled() -> AirPlayModeState {
        use catplay_carplay::modes::ResourceState;
        let mut modes = AirPlayModeState::default();
        modes.screen = ResourceState::ControllerHas;
        modes.main_audio = ResourceState::ControllerHas;
        modes
    }

    #[test]
    fn classify_and_combine_table() {
        let base = StreamSample {
            role: AudioRole::Main,
            audio_type: AudioType::Default,
            ready: true,
            output: false,
            evidence: AudioModeEvidence::default(),
        };
        let call = AudioModeEvidence { call: true, recognition: false, prompt: false };
        let recognition = AudioModeEvidence { call: false, recognition: true, prompt: false };
        let prompt = AudioModeEvidence { call: false, recognition: false, prompt: true };
        let cases = [
            (StreamSample { ready: false, audio_type: AudioType::Telephony, ..base }, Activity::Idle),
            (StreamSample { audio_type: AudioType::Telephony, ..base }, Activity::Interactive),
            (StreamSample { audio_type: AudioType::SpeechRecognition, output: true, ..base }, Activity::Interactive),
            (StreamSample { evidence: call, ..base }, Activity::Interactive),
            (StreamSample { evidence: recognition, ..base }, Activity::Interactive),
            (StreamSample { role: AudioRole::Alt, evidence: call, ..base }, Activity::Interactive),
            (StreamSample { role: AudioRole::Alt, evidence: recognition, ..base }, Activity::Interactive),
            (StreamSample { role: AudioRole::Alt, output: true, evidence: call, ..base }, Activity::Interactive),
            (StreamSample { role: AudioRole::Alt, output: true, evidence: recognition, ..base }, Activity::Interactive),
            (StreamSample { ready: false, role: AudioRole::Alt, evidence: recognition, ..base }, Activity::Idle),
            (StreamSample { output: false, ..base }, Activity::Idle),
            (StreamSample { output: true, ..base }, Activity::Unknown),
            (StreamSample { output: true, audio_type: AudioType::Media, ..base }, Activity::Media),
            (StreamSample { output: true, audio_type: AudioType::Alert, ..base }, Activity::Prompt),
            (StreamSample { role: AudioRole::Alt, output: true, evidence: prompt, ..base }, Activity::Prompt),
            (StreamSample { role: AudioRole::Alt, output: true, audio_type: AudioType::Media, evidence: prompt, ..base }, Activity::Prompt),
            (StreamSample { role: AudioRole::Alt, output: true, ..base }, Activity::Unknown),
            (StreamSample { role: AudioRole::Alt, output: true, audio_type: AudioType::Media, ..base }, Activity::Unknown),
        ];
        for (sample, expected) in cases {
            assert_eq!(classify_stream(sample), expected, "{sample:?}");
        }
        assert_eq!(combine_activity(Activity::Interactive, Activity::Prompt), Activity::Interactive);
        assert_eq!(combine_activity(Activity::Media, Activity::Prompt), Activity::Prompt);
        assert_eq!(combine_activity(Activity::Unknown, Activity::Interactive), Activity::Unknown);
        assert_eq!(combine_activity(Activity::Idle, Activity::Media), Activity::Media);
        assert_eq!(combine_activity(Activity::Idle, Activity::Idle), Activity::Idle);
    }

    #[test]
    fn idle_negotiated_streams_report_idle_and_do_not_duck_main() {
        let mut modes = main_controlled();
        modes.turn_by_turn = EntityEnum::Controller;
        let mut f = activity_fixture(&modes);
        // Alt is visible and playing with no data: idle, not a prompt. The
        // prompt hold starts expired because no output has been observed, so
        // even the first read must not duck main.
        f.main_prod.write(&[1000, -1000, 1000, -1000, 1000, -1000, 1000, -1000]);
        let mut out = [0i16; 8];
        assert_eq!(read_activity(&f, &mut out), Some(Activity::Unknown));
        assert_eq!(out[0], 1000, "idle alt stream ducked main on the first read");
        for _ in 0..40 {
            let mut out = [7i16; 8];
            assert_eq!(read_activity(&f, &mut out), Some(Activity::Idle));
            assert_eq!(out, [0; 8]);
        }
        // Once the idle alt hold has released, main plays at full gain.
        f.main_prod.write(&[1000, -1000, 1000, -1000, 1000, -1000, 1000, -1000]);
        let mut out = [0i16; 8];
        assert_eq!(read_activity(&f, &mut out), Some(Activity::Unknown));
        assert_eq!(out[0], 1000, "idle alt stream ducked main");
        f._main.on_event(AudioPlayerEvent::Stop);
        f._alt.on_event(AudioPlayerEvent::Stop);
    }

    #[test]
    fn call_and_recognition_silence_is_interactive() {
        use catplay_carplay::modes::SpeechState;
        // Call on main, silent interval: interactive.
        let mut modes = main_controlled();
        modes.phone_call = EntityEnum::Controller;
        let f = activity_fixture(&modes);
        let mut out = [5i16; 8];
        assert_eq!(read_activity(&f, &mut out), Some(Activity::Interactive));
        assert_eq!(out, [0; 8]);

        // Recognition on main, silent interval: interactive.
        let mut modes = main_controlled();
        modes.speech = SpeechState { entity: EntityEnum::Controller, mode: SpeechMode::RecognizingSpeech };
        let f = activity_fixture(&modes);
        assert_eq!(read_activity(&f, &mut out), Some(Activity::Interactive));

        // Telephony negotiated type alone is interactive, without mode evidence.
        let f = activity_fixture(&main_controlled());
        set_main_audio_type(&f, AudioType::Telephony);
        assert_eq!(read_activity(&f, &mut out), Some(Activity::Interactive));
    }

    #[test]
    fn explicit_types_classify_output_and_unclassified_output_is_unknown() {
        let modes = main_controlled();
        let samples = [1000i16; 8];
        let mut out = [0i16; 8];

        let mut f = activity_fixture(&modes);
        f.main_prod.write(&samples);
        assert_eq!(read_activity(&f, &mut out), Some(Activity::Unknown), "default main output");

        let mut f = activity_fixture(&modes);
        set_main_audio_type(&f, AudioType::Alert);
        f.main_prod.write(&samples);
        assert_eq!(read_activity(&f, &mut out), Some(Activity::Prompt), "alert main output");

        let mut f = activity_fixture(&modes);
        set_main_audio_type(&f, AudioType::Media);
        f.main_prod.write(&samples);
        assert_eq!(read_activity(&f, &mut out), Some(Activity::Media), "explicit media output");
    }

    /// Alt-only ownership: main audio belongs to the accessory, so only the
    /// alt stream can be visible. `f` adds the prompt or mode facts under test.
    fn alt_only(f: impl FnOnce(&mut AirPlayModeState)) -> AirPlayModeState {
        use catplay_carplay::modes::ResourceState;
        let mut modes = AirPlayModeState::default();
        modes.screen = ResourceState::ControllerHas;
        modes.main_audio = ResourceState::AccessoryHas;
        f(&mut modes);
        modes
    }

    #[test]
    fn alt_only_recognition_is_interactive_silent_or_not() {
        use catplay_carplay::modes::SpeechState;
        let modes = alt_only(|m| {
            m.speech = SpeechState { entity: EntityEnum::Controller, mode: SpeechMode::RecognizingSpeech };
        });
        let mut f = activity_fixture(&modes);
        let mut out = [5i16; 8];
        assert_eq!(read_activity(&f, &mut out), Some(Activity::Interactive), "quiet recognition");
        assert_eq!(out, [0; 8]);

        f.alt_prod.write(&[200, -200, 200, -200, 200, -200, 200, -200]);
        assert_eq!(read_activity(&f, &mut out), Some(Activity::Interactive), "recognition with alt output");
        assert_eq!(out[0], 200);
    }

    #[test]
    fn alt_only_call_is_interactive_for_default_alt_audio() {
        let modes = alt_only(|m| {
            m.phone_call = EntityEnum::Controller;
            m.turn_by_turn = EntityEnum::Controller;
        });
        let mut f = activity_fixture(&modes);
        let mut out = [5i16; 8];
        assert_eq!(read_activity(&f, &mut out), Some(Activity::Interactive), "quiet call");
        assert_eq!(out, [0; 8]);

        f.alt_prod.write(&[200, -200, 200, -200, 200, -200, 200, -200]);
        assert_eq!(read_activity(&f, &mut out), Some(Activity::Interactive), "call with alt output");
        assert_eq!(out[0], 200);
    }

    #[test]
    fn alt_only_speaking_prompt_is_idle_when_silent_and_prompt_with_output() {
        use catplay_carplay::modes::SpeechState;
        let modes = alt_only(|m| {
            m.speech = SpeechState { entity: EntityEnum::Controller, mode: SpeechMode::Speaking };
        });
        let mut f = activity_fixture(&modes);
        let mut out = [5i16; 8];
        assert_eq!(read_activity(&f, &mut out), Some(Activity::Idle), "silent speaking prompt");
        assert_eq!(out, [0; 8]);

        f.alt_prod.write(&[200, -200, 200, -200, 200, -200, 200, -200]);
        assert_eq!(read_activity(&f, &mut out), Some(Activity::Prompt), "speaking prompt output");
        assert_eq!(out[0], 200);
    }

    #[test]
    fn resampled_converter_carry_output_is_never_reported_idle() {
        let mut modes = main_controlled();
        modes.turn_by_turn = EntityEnum::Controller;
        // 44.1 kHz streams resample to the 48 kHz output, so the converter keeps
        // carry and history between reads. Every read that returns non-silent
        // PCM must report prompt output, including reads with no new ring samples.
        let mut f = activity_fixture_at_rate(&modes, 44100);
        let tone: Vec<i16> = (0..882 * 2).map(|i| if i % 2 == 0 { 3000 } else { -3000 }).collect();
        f.alt_prod.write(&tone);
        let mut out = [0i16; 960];
        let mut nonsilent_reads = 0;
        for _ in 0..16 {
            let activity = read_activity(&f, &mut out).expect("read accepted");
            if out.iter().any(|&v| v != 0) {
                nonsilent_reads += 1;
                assert_eq!(activity, Activity::Prompt, "non-silent PCM reported {activity:?}");
            }
        }
        assert!(nonsilent_reads > 0, "fixture produced no non-silent PCM");
    }

    #[test]
    fn alt_output_is_prompt_with_main_and_alt_pcm_mixed() {
        let mut modes = main_controlled();
        modes.turn_by_turn = EntityEnum::Controller;
        let mut f = activity_fixture(&modes);
        f.alt_prod.write(&[200, -200, 200, -200, 200, -200, 200, -200]);
        let mut out = [0i16; 8];
        assert_eq!(read_activity(&f, &mut out), Some(Activity::Prompt));
        assert_eq!(out[0], 200);
        assert_eq!(out[1], -200);

        // Main and alt both produce output, so main is ducked and the prompt is mixed in.
        f.main_prod.write(&[1000, -1000, 1000, -1000, 1000, -1000, 1000, -1000]);
        f.alt_prod.write(&[200, -200, 200, -200, 200, -200, 200, -200]);
        let mut both = [0i16; 8];
        assert_eq!(read_activity(&f, &mut both), Some(Activity::Unknown));
        let expected_main = (1000i32 * MAIN_DUCKED_GAIN_Q15 + 16384) / 32768;
        assert_eq!(both[0] as i32, expected_main + 200);
    }

    #[test]
    fn overlapping_sources_resolve_to_the_most_conservative_activity() {
        let mut call_and_prompt = main_controlled();
        call_and_prompt.phone_call = EntityEnum::Controller;
        call_and_prompt.turn_by_turn = EntityEnum::Controller;
        let mut f = activity_fixture(&call_and_prompt);
        set_main_audio_type(&f, AudioType::Media);
        f.main_prod.write(&[1000; 8]);
        f.alt_prod.write(&[200; 8]);
        let mut out = [0i16; 8];
        assert_eq!(read_activity(&f, &mut out), Some(Activity::Interactive), "call over prompt");

        let prompt_only = {
            let mut modes = main_controlled();
            modes.turn_by_turn = EntityEnum::Controller;
            modes
        };
        let mut f = activity_fixture(&prompt_only);
        set_main_audio_type(&f, AudioType::Media);
        f.main_prod.write(&[1000; 8]);
        f.alt_prod.write(&[200; 8]);
        assert_eq!(read_activity(&f, &mut out), Some(Activity::Prompt), "prompt over media");

        let mut f = activity_fixture(&prompt_only);
        f.main_prod.write(&[1000; 8]);
        f.alt_prod.write(&[200; 8]);
        assert_eq!(read_activity(&f, &mut out), Some(Activity::Unknown), "unknown over prompt");
    }

    #[test]
    fn stale_epoch_is_refused_and_consumes_nothing() {
        let mut f = activity_fixture(&main_controlled());
        f.main_prod.write(&[1234; 16]);
        let old = f.d.audio_epoch(f.out_id);
        f.d.0.lock().unwrap().bump_audio_epoch();
        let readable = |d: &Desktop| d.0.lock().unwrap().main_audio.as_mut().unwrap().ring.as_mut().unwrap().stat().readable;
        let before = readable(&f.d);
        assert_eq!(before, 16);
        let mut out = [99i16; 16];
        assert_eq!(f.d.read_pcm_epoch_activity(f.out_id, old, &mut out), None);
        assert_eq!(out, [0; 16]);
        assert_eq!(readable(&f.d), before, "stale epoch consumed replacement PCM");

        let new = f.d.audio_epoch(f.out_id);
        assert_eq!(f.d.read_pcm_epoch_activity(f.out_id, new, &mut out), Some(Activity::Unknown));
        assert_eq!(out[0], 1234);
        assert_eq!(readable(&f.d), 0);
    }

    #[test]
    fn short_reads_still_report_output_and_empty_rings_are_idle() {
        let mut modes = main_controlled();
        modes.turn_by_turn = EntityEnum::Controller;
        let mut f = activity_fixture(&modes);
        let mut out = [0i16; 16];
        assert_eq!(read_activity(&f, &mut out), Some(Activity::Idle), "empty alt ring");
        assert_eq!(out, [0; 16]);

        // Two frames available for an eight-frame read: partial output is still a prompt.
        f.alt_prod.write(&[200, -200, 200, -200]);
        assert_eq!(read_activity(&f, &mut out), Some(Activity::Prompt));
        assert_eq!(out[0], 200);
        assert_eq!(out[1], -200);
    }

    #[test]
    fn denied_contended_and_malformed_reads_return_none() {
        let modes = main_controlled();
        let f = activity_fixture(&modes);
        let mut out = [3i16; 8];
        let epoch = f.d.audio_epoch(f.out_id);

        // Wrong output id is refused.
        assert_eq!(f.d.read_pcm_epoch_activity(f.out_id + 1000, epoch, &mut out), None);
        assert_eq!(out, [0; 8]);

        // Odd sample count is not whole stereo frames.
        let mut odd = [3i16; 3];
        assert_eq!(f.d.read_pcm_epoch_activity(f.out_id, epoch, &mut odd), None);
        assert_eq!(odd, [0; 3]);

        // Denied speaker output is refused even with the current epoch.
        f.d.set_speaker_output_owned(false);
        let denied_epoch = f.d.audio_epoch(f.out_id);
        assert_eq!(f.d.read_pcm_epoch_activity(f.out_id, denied_epoch, &mut out), None);
        assert_eq!(out, [0; 8]);
        f.d.set_speaker_output_owned(true);

        // Lock contention is not success.
        let current = f.d.audio_epoch(f.out_id);
        let guard = f.d.0.lock().unwrap();
        assert_eq!(f.d.read_pcm_epoch_activity(f.out_id, current, &mut out), None);
        drop(guard);
        assert_eq!(out, [0; 8]);
    }

    #[test]
    fn lab_hid_matching_rejects_missing_duplicate_and_foreign_devices() {
        let mut info=InfoMessageResponse::default();
        let descriptor=catplay_hid::KnobReport::descriptor();
        assert!(lab_matching_hid(&info,&descriptor).is_none());
        let mut device=HidDevice{uuid:"test-knob".into(),display_uuid:DISPLAY_UUID.into(),hid_descriptor:descriptor.into(),..Default::default()};
        info.hid_devices.push(device.clone());
        assert!(lab_matching_hid(&info,&descriptor).is_some());
        device.uuid="other-knob".into();
        info.hid_devices.push(device.clone());
        assert!(lab_matching_hid(&info,&descriptor).is_none());
        info.hid_devices.pop();
        device.display_uuid="other-display".into();
        info.hid_devices.push(device);
        assert!(lab_matching_hid(&info,&descriptor).is_some());
        info.hid_devices[1].uuid="test-knob".into();
        assert!(lab_matching_hid(&info,&descriptor).is_none());
    }
    #[test]
    fn lab_protocol_is_allowlisted_and_event_ring_is_bounded() {
        let mut info = InfoMessageResponse::default();
        info.device_id = "private-device-marker".into();
        info.bluetooth_ids = vec!["private-bluetooth-marker".into()];
        info.name = "private-name-marker".into();
        info.displays.push(Display { uuid:"private-display-marker".into(), width_pixels:1280, height_pixels:720, ..Default::default() });
        let details = lab_protocol_details(&info);
        let value = format!("{details:?}");
        assert!(value.contains("1280x720"));
        assert!(!value.contains("private-"));
        let d = Desktop::new();
        {
            let mut s = d.0.lock().unwrap();
            for _ in 0..100 { s.lab_event("Test"); }
        }
        let events = d.lab_observation().unwrap().events;
        assert_eq!(events.len(),64);
        assert_eq!(events[0].sequence,37);
        assert_eq!(events[63].sequence,100);
        assert!(d.lab_command(catplay_desktop::lab::Command::DayMode, 1).is_none());
        assert!(!d.lab_touch(1, (500,500), true));
    }

    #[test]
    fn launcher_microphone_requires_opt_in_and_preserves_display() {
        let settings = catplay_desktop::settings::DesktopSettings {
            display_width: 1280,
            display_height: 720,
            fps: 60,
            microphone_device: Some("USB Mic".into()),
            ..Default::default()
        };
        let disabled = Desktop::from_launch_settings(&settings, false).unwrap();
        assert!(disabled.0.lock().unwrap().microphone_factory.is_none());
        assert_eq!(disabled.negotiated_display(), (1280, 720, 60));
        assert_eq!(disabled.0.lock().unwrap().microphone_device.as_deref(), Some("USB Mic"));
        let enabled = Desktop::from_launch_settings(&settings, true);
        #[cfg(feature = "cpal-capture")]
        {
            let enabled = enabled.unwrap();
            assert!(enabled.0.lock().unwrap().microphone_factory.is_some());
            assert!(enabled.0.lock().unwrap().microphone.upgrade().is_none());
            assert_eq!(enabled.negotiated_display(), (1280, 720, 60));
        }
        #[cfg(not(feature = "cpal-capture"))]
        assert!(enabled.is_err());
    }

    #[test]
    fn microphone_opt_in_and_ownership_revocation() {
        use catplay_carplay::audio::{AudioRecorderControl, AudioRecorderEvent, RingBuffer};
        use catplay_desktop_mic::SyntheticMicrophoneSource;
        use futures::executor::block_on;
        let format = AudioStreamBasicDescription::fill_pcm(16000, 16, 16, 1, false);
        for enabled in [false, true] {
            let d = if enabled {
                Desktop::with_microphone_source(MicrophonePermission::grant_user_consent(), || {
                    (MicrophoneConfig::default(), SyntheticMicrophoneSource::new())
                })
            } else { Desktop::new() };
            let id = {
                let mut s = d.0.lock().unwrap();
                s.session = Some(1);
                s.main_audio_visible = true;
                1
            };
            let mut receiver = Receiver { desktop: d.clone(), id: Some(id) };
            let result = block_on(receiver.open_audio(
                Duration::ZERO, StreamType::MainAudio, AudioType::SpeechRecognition,
                AudioFormat::PCM_16000_MONO, format, true,
            ));
            if !enabled {
                assert!(result.is_err());
                assert!(!d.set_microphone_device(Some("USB Mic")));
                assert!(block_on(receiver.open_microphone(StreamType::MainAudio, AudioType::SpeechRecognition, format)).is_err());
                continue;
            }
            let playback = result.unwrap();
            let mut mic = block_on(receiver.open_microphone(StreamType::MainAudio, AudioType::SpeechRecognition, format)).unwrap();
            assert!(block_on(receiver.open_microphone(StreamType::MainAudio, AudioType::SpeechRecognition, format)).is_err());
            let (ring, _) = RingBuffer::spsc(64);
            let control = AudioRecorderControl::default();
            mic.init(ring, format, control.clone()).unwrap();
            assert!(!control.is_running());
            mic.on_event(AudioRecorderEvent::Start);
            assert!(control.is_running());
            assert!(d.set_microphone_device(Some("USB Mic")));
            assert!(control.is_failed());
            assert!(d.microphone_enabled());
            assert_eq!(d.microphone_state(), catplay_desktop::MicrophoneState::ReconnectRequired);
            assert!(block_on(receiver.open_microphone(StreamType::MainAudio, AudioType::SpeechRecognition, format)).is_err());
            drop(playback);
            d.0.lock().unwrap().revoke_ownership();
            assert_eq!(d.microphone_state(), catplay_desktop::MicrophoneState::Enabled);
            mic.on_event(AudioRecorderEvent::Start);
            assert!(!control.is_running());
        }
    }

    #[test]
    fn microphone_leases_are_receiver_scoped_without_process_wide_arbitration() {
        use catplay_carplay::audio::{AudioRecorderControl, AudioRecorderEvent, RingBuffer};
        use catplay_desktop_mic::SyntheticMicrophoneSource;
        use futures::executor::block_on;
        let format = AudioStreamBasicDescription::fill_pcm(16000, 16, 16, 1, false);
        let open = || {
            let d = Desktop::with_microphone_source(MicrophonePermission::grant_user_consent(), || {
                (MicrophoneConfig::default(), SyntheticMicrophoneSource::new())
            });
            {
                let mut s = d.0.lock().unwrap();
                s.session = Some(1);
                s.main_audio_visible = true;
            }
            let mut receiver = Receiver { desktop: d.clone(), id: Some(1) };
            let playback = block_on(receiver.open_audio(
                Duration::ZERO,
                StreamType::MainAudio,
                AudioType::SpeechRecognition,
                AudioFormat::PCM_16000_MONO,
                format,
                true,
            ))
            .unwrap();
            let mic = block_on(receiver.open_microphone(
                StreamType::MainAudio,
                AudioType::SpeechRecognition,
                format,
            ))
            .unwrap();
            (d, receiver, playback, mic)
        };
        let (a, _receiver_a, _play_a, mut mic_a) = open();
        let (_b, _receiver_b, _play_b, mut mic_b) = open();
        let (ring_a, _) = RingBuffer::spsc(64);
        let (ring_b, _) = RingBuffer::spsc(64);
        let control_a = AudioRecorderControl::default();
        let control_b = AudioRecorderControl::default();
        mic_a.init(ring_a, format, control_a.clone()).unwrap();
        mic_b.init(ring_b, format, control_b.clone()).unwrap();
        mic_a.on_event(AudioRecorderEvent::Start);
        mic_b.on_event(AudioRecorderEvent::Start);
        assert!(control_a.is_running());
        assert!(control_b.is_running());
        // Mic ownership is per Desktop instance. Revoking one receiver must
        // not terminate the other's lease, and no process-wide focus exists.
        a.0.lock().unwrap().revoke_ownership();
        assert!(!control_a.is_running());
        assert!(control_b.is_running());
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
        let mut r = Receiver { desktop: d.clone(), id: Some(id) };
        let mut screen = block_on(r.open_screen(Duration::ZERO)).unwrap();
        block_on(screen.init()).unwrap();
        let cfg = AvccConfigExtended {
            hevc: false, width: 800, height: 480, video_latency: Duration::ZERO, respect_timestamps: true, view_rect: None,
            avcc: AvccConfig { nal_size_len: 4, sps_pps: vec![0, 0, 0, 1, 0x67, 0x42, 0, 0x1e, 0, 0, 0, 1, 0x68, 0xce] },
        };
        block_on(screen.set_avcc_config(cfg.clone())).unwrap();
        let make_frame = |nal| EncodedVideoFrame {
            pts: Pts(Instant::now()), width: 800, height: 480,
            data: BytesMut::from(&[0, 0, 0, 1, nal, 0x80][..]), config: None, nal_offsets: None, is_keyframe: None,
            header_buf: BytesMut::new(), chacha_tag_buf: BytesMut::new(),
        };
        block_on(screen.process_frame(make_frame(0x41))).unwrap();
        assert!(d.pop_video().is_none());
        block_on(screen.process_frame(make_frame(0x65))).unwrap();
        let (_, frame) = d.pop_video().unwrap();
        assert!(frame.keyframe && frame.annex_b.starts_with(&cfg.avcc.sps_pps));
        assert!(d.is_current(frame.generation));
        // A repeated config must preserve the current frame and allow
        // subsequent non-IDR packets, without a generation reset.
        block_on(screen.set_avcc_config(cfg.clone())).unwrap();
        assert!(d.is_current(frame.generation));
        assert!(d.can_retain(frame.ownership_epoch));
        block_on(screen.process_frame(make_frame(0x41))).unwrap();
        let (_, continuation) = d.pop_video().unwrap();
        assert_eq!(continuation.generation, frame.generation);
        assert_eq!(continuation.ownership_epoch, frame.ownership_epoch);

        let mut changed = cfg;
        changed.avcc.sps_pps.push(0x80);
        block_on(screen.set_avcc_config(changed)).unwrap();
        assert!(!d.is_current(frame.generation));
        assert!(!d.can_retain(frame.ownership_epoch));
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
            view_rect: None,
            avcc: AvccConfig {
                nal_size_len: 4,
                sps_pps: vec![0, 0, 0, 1, 0x67, 0x42, 0, 0x1e, 0, 0, 0, 1, 0x68, 0xce],
            },
        };
        block_on(screen.set_avcc_config(cfg)).unwrap();
        (r, screen)
    }

    #[test]
    fn hevc_requires_verified_decoder_and_negotiation_per_session() {
        use futures::executor::block_on;
        use catplay_carplay::video::AvccConfig;
        let d = Desktop::new();
        let id = setup_session(&d);
        let mut r = Receiver { desktop:d.clone(), id:Some(id) };
        let mut info = InfoMessageResponse::default();
        block_on(r.on_info(&mut info));
        assert!(info.hevc_info.is_none());
        d.hevc_decoder_ready(true);
        assert!(block_on(r.negotiate_features(&[ControllerFeature::Hevc])).is_empty());
        r.stop();
        let id = setup_session(&d);
        let mut r = Receiver { desktop:d.clone(), id:Some(id) };
        let mut info = InfoMessageResponse::default();
        block_on(r.on_info(&mut info));
        assert!(info.hevc_info.is_some());
        assert!(block_on(r.negotiate_features(&[])).is_empty());
        let mut screen = block_on(r.open_screen(Duration::ZERO)).unwrap();
        let sets = "0000000140010c01ffff01600000030090000003000003001eba02400000000142010101600000030090000003000003001ea020810596e92930bc05a020000003002000000303c1000000014401c0718112";
        let bytes: Vec<u8> = (0..sets.len()).step_by(2).map(|i|u8::from_str_radix(&sets[i..i+2],16).unwrap()).collect();
        let config = AvccConfigExtended { hevc:true,width:64,height:64, video_latency:Duration::ZERO, respect_timestamps:true, view_rect: None,
            avcc:AvccConfig {nal_size_len:4,sps_pps:bytes} };
        assert!(hevc_main::parameter_sets(&config));
        assert!(block_on(screen.set_avcc_config(config.clone())).is_err());
        assert_eq!(block_on(r.negotiate_features(&[ControllerFeature::Hevc])),vec![ControllerFeature::Hevc]);
        block_on(screen.set_avcc_config(config)).unwrap();
        let mut frame = make_encoded_frame(40,0);
        frame.width=64; frame.height=64;
        frame.data=bytes::BytesMut::from(&[0,0,0,1,40,1,0xad,0xe0][..]);
        block_on(screen.process_frame(frame.clone())).unwrap();
        let (_,queued)=d.pop_video().unwrap();
        assert_eq!(queued.codec,catplay_desktop::VideoCodec::HevcMain);
        assert!(queued.keyframe);
        d.hevc_decoder_ready(false);
        assert!(block_on(screen.process_frame(frame)).is_err());
    }

    #[test]
    fn hevc_sps_parser_rejects_non_main_and_truncation() {
        let main = "42010101600000030090000003000003001ea020810596e92930bc05a020000003002000000303c1";
        let bytes: Vec<u8> = (0..main.len()).step_by(2).map(|i|u8::from_str_radix(&main[i..i+2],16).unwrap()).collect();
        assert!(hevc_main::sps(&bytes));
        for len in 0..10 { assert!(!hevc_main::sps(&bytes[..len])); }
        let mut not_main=bytes.clone();
        not_main[3]=(not_main[3]&0xe0)|2;
        assert!(!hevc_main::sps(&not_main));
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
        let diagnostics = d.diagnostics().unwrap();
        assert_eq!(diagnostics.video_received, 2);
        assert_eq!(diagnostics.video_keyframes, 2);
        assert!(diagnostics.video_nals >= 2);
        assert!(diagnostics.video_bytes > 0);
        assert_eq!(diagnostics.video_generation_changes, t.generation_changes);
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
        let now = Instant::now();
        let mut key = make_encoded_frame(0x65, 0);
        key.pts.0 = now;
        block_on(screen.process_frame(key)).unwrap();
        // Increasing but implausibly distant PTS passes queue admission
        // and is rejected by the presentation deadline check.
        let mut future = make_encoded_frame(0x41, 0);
        future.pts.0 = now + Duration::from_secs(60);
        block_on(screen.process_frame(future)).unwrap();
        let (_, frame) = d.pop_video().unwrap();
        assert!(frame.keyframe);
        assert!(d.pop_video().is_none());
        let first = d.telemetry();
        assert_eq!(first.invalid_timestamps, 1);
        assert_eq!(first.queue.invalid_timestamps, 0);
        assert_eq!(d.telemetry(), first, "telemetry snapshots must not accumulate queue counts");

        // A backward PTS exercises the distinct queue-admission counter.
        let mut regressing = make_encoded_frame(0x41, 0);
        regressing.pts.0 = now;
        block_on(screen.process_frame(regressing)).unwrap();
        let combined = d.telemetry();
        assert_eq!(combined.invalid_timestamps, 2);
        assert_eq!(combined.queue.invalid_timestamps, 1);
        assert_eq!(d.telemetry(), combined, "queue counts must not be double counted");
        let mut recovery = make_encoded_frame(0x65, 0);
        recovery.pts.0 = Instant::now();
        block_on(screen.process_frame(recovery)).unwrap();
        assert!(d.pop_video().unwrap().1.keyframe);
    }

    #[test]
    fn speaker_output_ownership_is_independent_and_revocation_flushes_output() {
        let d = Desktop::new();
        setup_session(&d);
        let (_, id, mut player, mut producer) = open_player(&d, AudioRole::Main, StreamType::MainAudio, pcm(48000, 2), 1024);
        let (_, _alt_id, mut alt_player, mut alt_producer) = open_player(&d, AudioRole::Alt, StreamType::AltAudio, pcm(48000, 2), 1024);
        player.on_event(AudioPlayerEvent::Start);
        alt_player.on_event(AudioPlayerEvent::Start);
        producer.write(&[1234; 16]);
        alt_producer.write(&[1234; 16]);
        assert!(PresentationSource::audio_valid(&d, id));
        assert!(PresentationSource::speaker_output_owned(&d));

        let lease = Arc::new(MicrophoneLease::default());
        let protocol_before = {
            let mut s = d.0.lock().unwrap();
            s.microphone = Arc::downgrade(&lease);
            (s.main_audio_visible, s.alt_audio_visible, s.session, s.output_audio_id, s.handle.is_some())
        };
        let mic_before = lease.capture_status();
        d.set_speaker_output_owned(false);
        assert!(!PresentationSource::audio_valid(&d, id));
        assert!(!PresentationSource::speaker_output_owned(&d));
        let mut silent = [9i16; 4];
        let epoch = d.audio_epoch(id);
        assert!(!PresentationSource::read_pcm_epoch(&d, id, epoch, &mut silent));
        assert_eq!(silent, [0; 4]);
        {
            let mut s = d.0.lock().unwrap();
            let a = s.main_audio.as_mut().unwrap();
            assert_eq!(a.converter.carry_frames(), 0, "revocation retained converter carry");
            assert_eq!(a.ring.as_mut().map(|r| r.stat().readable), Some(0), "revocation retained queued output");
            let alt = s.alt_audio.as_mut().unwrap();
            assert_eq!(alt.converter.carry_frames(), 0, "revocation retained alt converter carry");
            assert_eq!(alt.ring.as_mut().map(|r| r.stat().readable), Some(0), "revocation retained queued alt output");
        }
        assert_eq!(mic_before, lease.capture_status(), "speaker grant revoked microphone");
        assert_ne!(lease.capture_status(), "revoked");
        {
            let s = d.0.lock().unwrap();
            assert_eq!(protocol_before, (s.main_audio_visible, s.alt_audio_visible, s.session, s.output_audio_id, s.handle.is_some()));
        }

        d.set_speaker_output_owned(true);
        assert!(PresentationSource::audio_valid(&d, id));
        assert_eq!(mic_before, lease.capture_status());
        let protocol_after = {
            let s = d.0.lock().unwrap();
            (s.main_audio_visible, s.alt_audio_visible, s.session, s.output_audio_id, s.handle.is_some())
        };
        assert_eq!(protocol_before, protocol_after, "speaker output changed protocol/pairing state");
        player.on_event(AudioPlayerEvent::Stop);
        alt_player.on_event(AudioPlayerEvent::Stop);
    }

    #[test]
    fn atomic_audio_epoch_bumps_on_ownership_change() {
        let d = Desktop::new();
        setup_session(&d);
        let e0 = d.audio_epoch(0);
        let (_, id, mut player, mut producer) = open_player(&d, AudioRole::Main, StreamType::MainAudio, pcm(48000, 2), 1024);
        assert!(d.audio_epoch(id) > e0);
        let old = d.audio_epoch(id);
        player.on_event(AudioPlayerEvent::Pause);
        player.on_event(AudioPlayerEvent::Start);
        let new = d.audio_epoch(id);
        assert!(new > old);
        producer.write(&[1234; 16]);
        let readable = || {
            d.0.lock().unwrap().main_audio.as_mut().unwrap()
                .ring.as_mut().unwrap().stat().readable
        };
        let before = readable();
        assert!(before > 0);
        let mut out = [99; 16];
        // Exercise the public callback interface, not just the locked helper.
        assert!(!PresentationSource::read_pcm_epoch(&d, id, old, &mut out));
        assert_eq!(out, [0; 16]);
        assert_eq!(readable(), before, "stale callback consumed replacement PCM");
        // Same stream id, new epoch. Only the current callback may consume PCM.
        assert!(PresentationSource::read_pcm_epoch(&d, id, new, &mut out));
        assert!(out.iter().any(|&s| s != 0));
        assert!(readable() < before);
        player.on_event(AudioPlayerEvent::Stop);
        assert!(d.audio_epoch(id) > new);
        assert!(!d.audio_valid(id));
    }

    #[test]
    fn epoch_tagged_read_contention_is_silence_without_consuming() {
        let d = Desktop::new();
        setup_session(&d);
        let (_, id, mut player, mut producer) = open_player(&d, AudioRole::Main, StreamType::MainAudio, pcm(48000, 2), 1024);
        producer.write(&[7, 8, 9, 10]);
        player.on_event(AudioPlayerEvent::Start);
        let epoch = d.audio_epoch(id);
        let readable = || {
            d.0.lock().unwrap().main_audio.as_mut().unwrap()
                .ring.as_mut().unwrap().stat().readable
        };
        let before = readable();
        assert!(before > 0);
        let guard = d.0.lock().unwrap();
        let mut out = [9i16; 4];
        assert!(!PresentationSource::read_pcm_epoch(&d, id, epoch, &mut out), "contention is not success");
        assert_eq!(out, [0; 4]);
        drop(guard);
        assert_eq!(readable(), before, "contention must not consume the ring");
        let mut out = [0i16; 4];
        assert!(PresentationSource::read_pcm_epoch(&d, id, epoch, &mut out));
        assert!(out.iter().any(|&s| s != 0), "current epoch still sees the original samples");
    }

    #[test]
    fn preset_launch_and_live_queue_reconfiguration() {
        use catplay_desktop::settings::{DesktopSettings, PerformancePreset, VIDEO_QUEUE_BYTES_HIGH, VIDEO_QUEUE_BYTES_STANDARD};
        use futures::executor::block_on;

        for (preset, expected_limits, expected_display) in [
            (PerformancePreset::LowLatency, (4, VIDEO_QUEUE_BYTES_STANDARD), (800, 480, 60)),
            (PerformancePreset::Balanced, (8, VIDEO_QUEUE_BYTES_STANDARD), (1280, 720, 30)),
            (PerformancePreset::HighQuality, (12, VIDEO_QUEUE_BYTES_HIGH), (1920, 1080, 30)),
        ] {
            let mut s = DesktopSettings::default();
            preset.apply(&mut s);
            let d = Desktop::from_launch_settings(&s, false).unwrap();
            assert_eq!(d.video_queue_limits(), expected_limits);
            assert_eq!(d.negotiated_display(), expected_display);
            assert_eq!(d.display_size(), (expected_display.0, expected_display.1));
        }

        // Stage the lower limits while the High Quality stream has buffered frames.
        let mut hq = DesktopSettings::default();
        PerformancePreset::HighQuality.apply(&mut hq);
        let d = Desktop::from_launch_settings(&hq, false).unwrap();
        let (_r, mut screen) = open_configured_screen(&d);
        block_on(screen.process_frame(make_encoded_frame(0x65, 0))).unwrap();
        for i in 1..6 {
            block_on(screen.process_frame(make_encoded_frame(0x41, i * 33_333))).unwrap();
        }
        assert_eq!(d.diagnostics().unwrap().video_queue_depth, 6);
        let prev_gen = d.0.lock().unwrap().video_generation.unwrap();

        let mut low = DesktopSettings::default();
        PerformancePreset::LowLatency.apply(&mut low);
        assert!(d.apply_desktop_settings(&low));
        assert!(d.reconnect_required());
        assert_eq!(d.video_queue_limits(), (4, VIDEO_QUEUE_BYTES_STANDARD));
        assert_eq!(d.diagnostics().unwrap().video_queue_depth, 6);
        assert!(d.is_current(prev_gen));
        assert_eq!(d.display_size(), (1920, 1080), "active display must wait for reconnect");
        assert_eq!(d.negotiated_display(), (800, 480, 60));

        drop(screen);
        let state = d.0.lock().unwrap();
        assert_eq!((state.queue.max_frames(), state.queue.max_bytes()), (4, VIDEO_QUEUE_BYTES_STANDARD));
        assert!(state.video_generation.is_none());
    }
    fn view_area_declaration() -> catplay_carplay::msg::ViewAreaDeclaration {
        use catplay_carplay::msg::{ViewArea, ViewAreaDeclaration};
        let area = |width, height| ViewArea {
            origin_x_pixels: 0,
            origin_y_pixels: 0,
            width_pixels: width,
            height_pixels: height,
            safe_area: None,
            view_area_status_bar_edge: Some(1),
            view_area_transition_control: None,
        };
        ViewAreaDeclaration {
            view_areas: vec![area(800, 480), area(480, 480)],
            initial_view_area: 0,
            adjacent_view_areas: vec![1],
            view_area_transition_control: true,
        }
    }

    #[test]
    fn declared_set_change_requires_reconnect_but_area_selection_does_not() {
        let d = Desktop::new();
        let declaration = view_area_declaration();
        assert!(!d.set_view_area_declaration(Some(declaration.clone())));
        assert!(!d.reconnect_required());

        let _session = setup_session(&d);
        {
            let mut s = d.0.lock().unwrap();
            s.sync_view_area_declaration(true);
            let view_area = s.view_area.as_mut().unwrap();
            view_area.set_negotiated(true);
            view_area.set_generation(1);
        }
        // Selecting an already-declared area is in-session.
        assert!(d.request_view_area(1).is_some());
        assert!(!d.reconnect_required());
        // The declared set itself is negotiated in /info: stage + reconnect.
        let mut changed = declaration.clone();
        changed.adjacent_view_areas = vec![];
        assert!(d.set_view_area_declaration(Some(changed)));
        assert!(d.reconnect_required());
    }

    #[test]
    fn view_area_request_refuses_undeclared_active_and_duplicate_targets() {
        let d = Desktop::new();
        d.set_view_area_declaration(Some(view_area_declaration()));
        {
            let mut s = d.0.lock().unwrap();
            s.sync_view_area_declaration(true);
            let view_area = s.view_area.as_mut().unwrap();
            view_area.set_negotiated(true);
            view_area.set_generation(1);
        }
        assert!(d.request_view_area(1).is_some());
        assert!(d.request_view_area(1).is_none(), "in-flight target is not duplicated");
        assert!(d.request_view_area(2).is_none(), "undeclared index");
        assert!(d.request_view_area(0).is_none(), "already active");
    }

    #[test]
    fn crop_only_video_config_keeps_generation_and_commits_touch_rect() {
        use catplay_carplay::video::{AvccConfig, AvccConfigExtended, VideoViewRect};
        use futures::executor::block_on;

        let d = Desktop::new();
        d.set_view_area_declaration(Some(view_area_declaration()));
        {
            let mut s = d.0.lock().unwrap();
            s.sync_view_area_declaration(true);
            s.view_area.as_mut().unwrap().set_negotiated(true);
        }
        let (_r, mut screen) = open_configured_screen(&d);
        let generation = d.0.lock().unwrap().video_generation.unwrap();

        // Same codec parameters, only the in-band crop moves to area 1.
        let cfg = AvccConfigExtended {
            hevc: false,
            width: 800,
            height: 480,
            video_latency: Duration::ZERO,
            respect_timestamps: true,
            view_rect: Some(VideoViewRect {
                origin_x: 0,
                origin_y: 0,
                width: 480,
                height: 480,
            }),
            avcc: AvccConfig {
                nal_size_len: 4,
                sps_pps: vec![0, 0, 0, 1, 0x67, 0x42, 0, 0x1e, 0, 0, 0, 1, 0x68, 0xce],
            },
        };
        block_on(screen.set_avcc_config(cfg)).unwrap();
        assert_eq!(
            d.0.lock().unwrap().video_generation,
            Some(generation),
            "a view-area transition must not create a new video epoch"
        );
        assert_eq!(
            d.active_view_rect(),
            Some(catplay_desktop::ViewRect {
                x: 0,
                y: 0,
                width: 480,
                height: 480
            })
        );
    }
}

#[cfg(test)]
mod bitstream_structure_tests {
    use super::H264Structure;
    #[test]
    fn counts_slices_parameter_sets_and_idr_gaps_without_payloads() {
        let mut s = H264Structure::default();
        s.observe([0x67, 0x68, 0x65, 0x65].into_iter(), 100, 1000);
        s.observe([0x41].into_iter(), 20, 2000);
        s.observe([0x65].into_iter(), 50, 4000);
        assert_eq!((s.frames, s.bytes, s.multi_slice, s.max_slices), (3, 170, 1, 2));
        assert_eq!((s.nals[7], s.nals[8], s.nals[5], s.nals[1]), (1, 1, 3, 1));
        assert_eq!(s.min_idr_gap_us, Some(3000));
        assert_eq!(s.max_idr_gap_us, 3000);
    }
}
