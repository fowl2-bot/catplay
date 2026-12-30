//! Read-only, transport-independent runtime observations. No configuration or raw
//! errors enter this module. One bounded latest value; serialization is outside
//! the lock. Physical radio, firmware acceptance and recovery remain unknown.
use crate::audio_diagnostics::AudioDiagnosticsV1;
use crate::audio_pipeline::{AudioPipelineV1, QueueObservation};
use crate::event_history::{EventRing, EventsDocument};
use crate::headunit_diagnostics::{ControllerCapabilities, HeadUnitDiagnosticsV1};
use catplay_carplay::msg::{ControllerFeature, InfoMessageResponse};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkState {
    #[default]
    Unknown,
    Unavailable,
    Disconnected,
    Connecting,
    Paired,
    Connected,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayState {
    #[default]
    Unknown,
    Unsupported,
    Inactive,
    Offered,
    Negotiated,
    Active,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    #[default]
    Unknown,
    Available,
    Unavailable,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Freshness {
    Fresh,
    Stale,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    TransportUnavailable,
    CarSessionError,
    StatusSourceStopped,
}
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorOrigin {
    Engine,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Source {
    pub availability: Availability,
    pub last_transition_at: Option<String>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Revisions {
    pub engine: Option<&'static str>,
    pub firmware: Option<&'static str>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Links {
    pub car_usb: LinkState,
    pub phone_session: LinkState,
    pub bluetooth: LinkState,
    pub wifi: LinkState,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Dimensions {
    pub width_px: Option<u32>,
    pub height_px: Option<u32>,
    pub max_fps: Option<u32>,
    pub dpi: Option<u32>,
}
impl Dimensions {
    pub(crate) fn observed(width: u32, height: u32, fps: Option<u32>, dpi: f64) -> Self {
        Self {
            width_px: (1..=16384).contains(&width).then_some(width),
            height_px: (1..=16384).contains(&height).then_some(height),
            max_fps: fps.filter(|f| (1..=240).contains(f)),
            dpi: (dpi.is_finite() && (1.0..=2000.0).contains(&dpi)).then_some(dpi.round() as u32),
        }
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Displays {
    pub main: DisplayState,
    pub alternate: DisplayState,
    pub negotiated: Dimensions,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Platform {
    pub board_id: Option<&'static str>,
    pub soc: Option<&'static str>,
    pub radio: Option<&'static str>,
    pub ram_bytes: Option<u64>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Acceptance {
    pub target_artifacts_verified: Option<bool>,
    pub root_medium_verified: Option<bool>,
    pub recovery_verified: Option<bool>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct LastError {
    pub code: Option<ErrorCode>,
    pub origin: Option<ErrorOrigin>,
}
/// Version 1 snapshot matching the host-only CatPlay status contract. All text
/// is generated timestamps or fixed identifiers, never a config/debug dump.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StatusSnapshot {
    pub schema_version: u8,
    pub captured_at: String,
    pub source: Source,
    pub revisions: Revisions,
    pub links: Links,
    pub displays: Displays,
    pub platform: Platform,
    pub acceptance: Acceptance,
    pub last_error: LastError,
}
#[derive(Clone, Debug)]
pub struct StatusRead {
    pub snapshot: StatusSnapshot,
    pub freshness: Freshness,
}
impl StatusRead {
    pub fn to_json(&self) -> Result<String, StatusEncodeError> {
        if self.snapshot.captured_at.is_empty() {
            return Err(StatusEncodeError::InvalidClock);
        }
        serde_json::to_string(&self.snapshot).map_err(StatusEncodeError::Serialize)
    }

    /// Encode the unchanged status-v1 JSON contract into the caller's writer.
    /// The file publisher uses a sized byte Vec to avoid the repeated growth
    /// allocations in `to_string`; this does not require a stack-sized buffer
    /// or a new browser/firmware binary codec.
    pub fn write_json(&self, writer: impl std::io::Write) -> Result<(), StatusEncodeError> {
        if self.snapshot.captured_at.is_empty() {
            return Err(StatusEncodeError::InvalidClock);
        }
        serde_json::to_writer(writer, &self.snapshot).map_err(StatusEncodeError::Serialize)
    }
}
#[derive(Debug, thiserror::Error)]
pub enum StatusEncodeError {
    #[error("runtime wall clock cannot be represented by status v1")]
    InvalidClock,
    #[error("status serialization failed")]
    Serialize(#[source] serde_json::Error),
}

struct State {
    snapshot: StatusSnapshot,
    headunit: Option<HeadUnitDiagnosticsV1>,
    audio: Option<AudioDiagnosticsV1>,
    audio_pipeline: Option<(AudioPipelineV1, Instant)>,
    audio_generation: u64,
    captured: Instant,
    wall: SystemTime,
    generation: u64,
    session: bool,
    inviting: bool,
    alternate_supported: bool,
    alive: bool,
    events: EventRing,
}
/// Linux CLOCK_BOOTTIME is monotonic since kernel boot (including suspend).
/// A process-relative Instant would mislabel time as "dongle uptime" and
/// restart whenever CatPlay restarts. If unavailable, skip the observation.
fn boot_uptime_ms() -> Option<u64> {
    let mut time = std::mem::MaybeUninit::<libc::timespec>::uninit();
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, time.as_mut_ptr()) } != 0 {
        return None;
    }
    let time = unsafe { time.assume_init() };
    let seconds = u64::try_from(time.tv_sec).ok()?;
    let nanos = u64::try_from(time.tv_nsec).ok()?;
    if nanos >= 1_000_000_000 {
        return None;
    }
    seconds.checked_mul(1000)?.checked_add(nanos / 1_000_000)
}

fn timestamp(wall: SystemTime) -> Option<String> {
    let d = wall.duration_since(UNIX_EPOCH).ok()?;
    let seconds = i64::try_from(d.as_secs()).ok()?;
    let date = DateTime::<Utc>::from_timestamp(seconds, d.subsec_nanos())?;
    // v1 requires a short ISO8601 timestamp; reject clocks outside four-digit years.
    let value = date.to_rfc3339_opts(SecondsFormat::Millis, true);
    (value.len() <= 35 && value.as_bytes().get(4) == Some(&b'-')).then_some(value)
}
fn revision() -> Option<&'static str> {
    option_env!("CATPLAY_ENGINE_REVISION").filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}
/// Owns the status source lifetime. Dropping Main makes retained readers
/// unavailable even when detached session tasks still hold a producer clone.
pub(crate) struct RuntimeStatus {
    publisher: StatusPublisher,
}
impl RuntimeStatus {
    pub(crate) fn new() -> Self {
        Self::at(SystemTime::now(), Instant::now())
    }
    fn at(wall: SystemTime, mono: Instant) -> Self {
        let publisher = StatusPublisher(Arc::new(Mutex::new(State {
            snapshot: StatusSnapshot {
                schema_version: 1,
                captured_at: timestamp(wall).unwrap_or_default(),
                source: Source::default(),
                revisions: Revisions {
                    engine: revision(),
                    firmware: None,
                },
                links: Links::default(),
                displays: Displays::default(),
                platform: Platform::default(),
                acceptance: Acceptance::default(),
                last_error: LastError::default(),
            },
            headunit: None,
            audio: None,
            audio_pipeline: None,
            audio_generation: 0,
            captured: mono,
            wall,
            generation: 0,
            session: false,
            inviting: false,
            alternate_supported: false,
            alive: true,
            events: EventRing::new(),
        })));
        Self { publisher }
    }
    pub(crate) fn publisher(&self) -> StatusPublisher {
        self.publisher.clone()
    }
    pub(crate) fn reader(&self) -> StatusReader {
        StatusReader(self.publisher.0.clone())
    }
    pub(crate) fn heartbeat(&self) {
        let now = timestamp(SystemTime::now());
        self.publisher.update(None, |s| {
            if s.session
                && let Some(headunit) = s.headunit.as_mut()
                && let Some(now) = now
            {
                headunit.car_observed_at = now;
            }
        });
    }
}
impl Drop for RuntimeStatus {
    fn drop(&mut self) {
        self.publisher.update(None, |s| {
            s.alive = false;
            s.session = false;
            s.headunit = None;
            s.audio = None;
            s.audio_pipeline = None;
            s.snapshot.source.availability = Availability::Unavailable;
            s.snapshot.links = Links {
                car_usb: LinkState::Unavailable,
                phone_session: LinkState::Unavailable,
                ..Default::default()
            };
            s.snapshot.displays = Displays::default();
            s.snapshot.last_error = LastError {
                code: Some(ErrorCode::StatusSourceStopped),
                origin: Some(ErrorOrigin::Engine),
            };
        });
    }
}
/// Cloneable consumer capability. It cannot mutate engine state. Age is based
/// on the last producer observation, not the time of this read.
#[derive(Clone, Debug)]
pub struct HeadUnitRead {
    pub snapshot: HeadUnitDiagnosticsV1,
    pub freshness: Freshness,
}
#[derive(Clone, Debug)]
pub struct EventRead {
    pub snapshot: EventsDocument,
    pub freshness: Freshness,
}
#[derive(Clone, Debug)]
pub struct AudioRead {
    pub snapshot: AudioDiagnosticsV1,
    pub freshness: Freshness,
}
#[derive(Clone, Debug)]
pub struct AudioPipelineRead {
    pub snapshot: AudioPipelineV1,
    pub freshness: Freshness,
}
#[derive(Clone)]
pub struct StatusReader(Arc<Mutex<State>>);
impl StatusReader {
    /// Only redacted, fixed-enum events are exposed. The counter resets on
    /// each engine process start. A stale reader must not be exported.
    pub fn read_events(&self, max_age: Duration) -> EventRead {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        EventRead {
            snapshot: state.events.snapshot(),
            freshness: if !state.alive || Instant::now().saturating_duration_since(state.captured) > max_age {
                Freshness::Stale
            } else {
                Freshness::Fresh
            },
        }
    }
    /// Separate diagnostic DTO, never appended to the strict status-v1 JSON.
    /// It is present only during the car session whose /info produced it.
    pub fn read_headunit(&self, max_age: Duration) -> Option<HeadUnitRead> {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if !state.alive || !state.session {
            return None;
        }
        state.headunit.clone().map(|snapshot| HeadUnitRead {
            snapshot,
            freshness: if Instant::now().saturating_duration_since(state.captured) > max_age {
                Freshness::Stale
            } else {
                Freshness::Fresh
            },
        })
    }
    /// The pipeline is fresh only after an actual proxy worker observation.
    /// Unlike the audio lifecycle DTO, a heartbeat does not refresh this.
    pub fn read_audio_pipeline(&self, max_age: Duration) -> Option<AudioPipelineRead> {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if !state.alive || !state.session || state.audio.is_none() {
            return None;
        }
        let (snapshot, observed) = state.audio_pipeline.as_ref()?;
        let age = Instant::now().saturating_duration_since(*observed);
        Some(AudioPipelineRead {
            snapshot: snapshot.clone(),
            freshness: if age > max_age || Instant::now().saturating_duration_since(state.captured) > max_age {
                Freshness::Stale
            } else {
                Freshness::Fresh
            },
        })
    }
    /// A currently owned audio player/SETUP handle is the authority. The
    /// existing engine heartbeat stamps this retained lifecycle observation;
    /// no microphone data, audio packets or guessed counters are sampled.
    pub fn read_audio(&self, max_age: Duration) -> Option<AudioRead> {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if !state.alive || !state.session {
            return None;
        }
        let mut snapshot = state.audio.clone()?;
        snapshot.sampled_at = timestamp(state.wall)?;
        Some(AudioRead {
            snapshot,
            freshness: if Instant::now().saturating_duration_since(state.captured) > max_age {
                Freshness::Stale
            } else {
                Freshness::Fresh
            },
        })
    }
    pub fn read(&self, max_age: Duration) -> StatusRead {
        self.read_at(Instant::now(), max_age)
    }
    fn read_at(&self, now: Instant, max_age: Duration) -> StatusRead {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        StatusRead {
            snapshot: state.snapshot.clone(),
            freshness: if now.saturating_duration_since(state.captured) > max_age {
                Freshness::Stale
            } else {
                Freshness::Fresh
            },
        }
    }
}
#[derive(Clone)]
pub(crate) struct StatusPublisher(Arc<Mutex<State>>);
impl StatusPublisher {
    fn update(&self, generation: Option<u64>, f: impl FnOnce(&mut State)) {
        self.update_at(generation, SystemTime::now(), Instant::now(), f);
    }
    fn update_at(&self, generation: Option<u64>, wall: SystemTime, mono: Instant, f: impl FnOnce(&mut State)) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if !state.alive || generation.is_some_and(|g| g != state.generation || !state.session) {
            return;
        }
        let before = state.snapshot.clone();
        f(&mut state);
        if wall < state.wall {
            state.snapshot.source.last_transition_at = None;
        }
        if state.alive {
            state.snapshot.source.availability = Availability::Available;
        }
        if state.snapshot != before {
            state.snapshot.source.last_transition_at = timestamp(wall);
            let after = state.snapshot.clone();
            if let Some(uptime) = boot_uptime_ms() {
                state.events.observe_transition(&before, &after, uptime);
            }
        }
        state.snapshot.captured_at = timestamp(wall).unwrap_or_default();
        state.wall = wall;
        state.captured = mono;
    }
    pub(crate) fn transport(&self, car: LinkState, inviting: bool, failed: bool) {
        self.update(None, |s| {
            s.snapshot.links.car_usb = car;
            s.inviting = inviting;
            if car != LinkState::Connected {
                s.session = false;
                s.headunit = None;
                s.audio = None;
                s.audio_pipeline = None;
                s.snapshot.links.phone_session = if car == LinkState::Unavailable {
                    LinkState::Unavailable
                } else {
                    LinkState::Disconnected
                };
                s.snapshot.displays = Displays::default();
            } else if !s.session || s.snapshot.links.phone_session != LinkState::Connected {
                s.snapshot.links.phone_session = if inviting { LinkState::Connecting } else { LinkState::Disconnected };
            }
            if failed {
                s.snapshot.last_error = LastError {
                    code: Some(ErrorCode::TransportUnavailable),
                    origin: Some(ErrorOrigin::Engine),
                };
            }
        });
    }
    pub(crate) fn disabled(&self) {
        self.transport(LinkState::Unavailable, false, false);
    }
    pub(crate) fn car_connected(&self, dimensions: Dimensions, alternate_supported: bool) -> CarStatusSession {
        // Allocate the generation atomically with the initial snapshot.
        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        s.generation = s.generation.wrapping_add(1);
        let generation = s.generation;
        if s.alive {
            let before = s.snapshot.clone();
            s.session = true;
            s.headunit = None; // Never retain the previous car's capabilities.
            s.audio = None;
            s.audio_pipeline = None; // Never retain the previous phone's audio observations.
            s.alternate_supported = alternate_supported;
            s.snapshot.links.car_usb = LinkState::Connected;
            s.snapshot.links.phone_session = LinkState::Disconnected;
            s.snapshot.displays = Displays {
                main: DisplayState::Offered,
                alternate: if alternate_supported {
                    DisplayState::Inactive
                } else {
                    DisplayState::Unsupported
                },
                negotiated: dimensions,
            };
            s.snapshot.last_error = LastError::default();
            s.snapshot.source.availability = Availability::Available;
            let wall = SystemTime::now();
            s.snapshot.source.last_transition_at = timestamp(wall);
            s.snapshot.captured_at = timestamp(wall).unwrap_or_default();
            s.wall = wall;
            s.captured = Instant::now();
            let after = s.snapshot.clone();
            if let Some(uptime) = boot_uptime_ms() {
                s.events.observe_transition(&before, &after, uptime);
            }
        }
        CarStatusSession {
            publisher: self.clone(),
            generation,
        }
    }
}
/// Session generation prevents an older detached car task from overwriting a
/// newer connection, including its Drop/disconnect cleanup.
pub(crate) struct CarStatusSession {
    publisher: StatusPublisher,
    generation: u64,
}

/// One observed audio stream. The outer car and inner stream generations must
/// both match before callbacks may publish. Arc Drop clears the file source
/// when the *last* owner goes away, not when setup's local clone drops.
struct AudioObservation {
    publisher: StatusPublisher,
    car_generation: u64,
    stream_generation: u64,
}
#[derive(Clone)]
pub(crate) struct AudioStatusHandle(Arc<AudioObservation>);
impl AudioStatusHandle {
    fn update(&self, f: impl FnOnce(&mut AudioDiagnosticsV1)) {
        let owner = &self.0;
        owner.publisher.update(Some(owner.car_generation), |s| {
            if s.audio_generation == owner.stream_generation {
                if let Some(snapshot) = s.audio.as_mut() {
                    f(snapshot);
                }
            }
        });
    }
    /// Called by the existing PCM forwarding task only when both ring ends
    /// are present. No extra timer, media inspection, or inferred XRUNs.
    pub(crate) fn observe_pipeline(&self, observation: QueueObservation) {
        let owner = &self.0;
        let wall = SystemTime::now();
        let mono = Instant::now();
        let Some(stamp) = timestamp(wall) else {
            return;
        };
        owner.publisher.update(Some(owner.car_generation), |s| {
            if s.audio_generation != owner.stream_generation {
                return;
            }
            let Some(audio) = s.audio.as_ref() else {
                return;
            };
            if audio.output_route != "headunit" {
                return;
            }
            let (Some(rate), Some(channels)) = (audio.sample_rate_hz, audio.channels) else {
                return;
            };
            // The PCM worker reports a cumulative timeline count. Do not
            // add it to the previous published value after a throttled tick.
            let total = observation.transferred;
            s.audio_pipeline = AudioPipelineV1::from_observation(stamp, rate, channels, observation, total).map(|doc| (doc, mono));
        });
    }
    pub(crate) fn configured(&self, rate: u32, channels: u32) {
        self.update(|v| v.configured(rate, channels));
    }
    pub(crate) fn configured_target(&self, rate: u32, channels: u32, buffer_ms: u32) {
        self.update(|v| {
            v.configured(rate, channels);
            v.set_buffer_target(buffer_ms);
        });
    }
    pub(crate) fn configured_input(&self, duplex: bool) {
        self.update(|v| v.configured_input(duplex));
    }
    pub(crate) fn started(&self) {
        self.update(AudioDiagnosticsV1::started);
    }
    pub(crate) fn paused(&self) {
        self.update(AudioDiagnosticsV1::paused);
    }
    pub(crate) fn stopped(&self) {
        self.0.clear();
    }
}
impl AudioObservation {
    fn clear(&self) {
        self.publisher.update(Some(self.car_generation), |s| {
            if s.audio_generation == self.stream_generation {
                s.audio = None;
                s.audio_pipeline = None;
            }
        });
    }
}
impl Drop for AudioObservation {
    fn drop(&mut self) {
        self.clear();
    }
}
impl CarStatusSession {
    /// An actual iPhone audio SETUP begins a new bounded observation. An old
    /// player from the same car generation cannot overwrite a newer stream.
    pub(crate) fn begin_audio(&self) -> Option<AudioStatusHandle> {
        let observed = timestamp(SystemTime::now())?;
        let mut s = self.publisher.0.lock().unwrap_or_else(|e| e.into_inner());
        if !s.alive || !s.session || s.generation != self.generation {
            return None;
        }
        let serial = s.audio_generation.checked_add(1)?;
        s.audio_generation = serial;
        s.audio = Some(AudioDiagnosticsV1::starting(observed));
        s.audio_pipeline = None;
        drop(s);
        Some(AudioStatusHandle(Arc::new(AudioObservation {
            publisher: self.publisher.clone(),
            car_generation: self.generation,
            stream_generation: serial,
        })))
    }

    pub(crate) fn observe_headunit(&self, info: &InfoMessageResponse, car_enabled: &[ControllerFeature]) {
        if let Some(observed_at) = timestamp(SystemTime::now()) {
            let value = HeadUnitDiagnosticsV1::from_car_info(info, car_enabled, observed_at);
            self.publish_headunit(value);
        }
    }
    fn publish_headunit(&self, value: HeadUnitDiagnosticsV1) {
        self.publisher
            .update(Some(self.generation), move |s| s.headunit = Some(value));
    }
    pub(crate) fn phone_negotiated(&self, enabled: &[ControllerFeature]) {
        let features = ControllerCapabilities::from_enabled(enabled);
        self.publisher.update(Some(self.generation), move |s| {
            if let Some(car) = s.headunit.as_mut() {
                car.phone_negotiated = Some(features);
            }
        });
    }
    pub(crate) fn clear_phone_negotiation(&self) {
        self.publisher.update(Some(self.generation), |s| {
            if let Some(car) = s.headunit.as_mut() {
                car.phone_negotiated = None;
            }
        });
    }
    // Share the live, generation-scoped invitation observation without
    // cloning the serialized status document or starting another probe.
    pub(crate) fn phone_link(&self, has_peer: bool) -> LinkState {
        let state = self.publisher.0.lock().unwrap_or_else(|e| e.into_inner());
        if !state.alive || !state.session || state.generation != self.generation {
            return LinkState::Unknown;
        }
        if has_peer { LinkState::Connected }
        else if state.inviting { LinkState::Connecting }
        else { LinkState::Disconnected }
    }

    pub(crate) fn observe(&self, phone: bool, main: DisplayState, alternate: DisplayState) {
        self.publisher.update(Some(self.generation), |s| {
            s.snapshot.links.phone_session = if phone {
                LinkState::Connected
            } else if s.inviting {
                LinkState::Connecting
            } else {
                LinkState::Disconnected
            };
            s.snapshot.displays.main = main;
            s.snapshot.displays.alternate = if s.alternate_supported {
                alternate
            } else {
                DisplayState::Unsupported
            };
        });
    }
    pub(crate) fn phone_disconnected(&self) {
        self.publisher.update(Some(self.generation), |s| {
            s.inviting = false;
            s.snapshot.links.phone_session = LinkState::Disconnected;
            s.audio = None;
            s.audio_pipeline = None;
            if let Some(car) = s.headunit.as_mut() {
                car.phone_negotiated = None;
            }
        });
    }

    pub(crate) fn alternate_supported(&self, enabled: bool) {
        self.publisher.update(Some(self.generation), |s| {
            s.alternate_supported = enabled;
            s.snapshot.displays.alternate = if enabled {
                DisplayState::Inactive
            } else {
                DisplayState::Unsupported
            };
        });
    }
    pub(crate) fn failed(&self) {
        self.publisher.update(Some(self.generation), |s| {
            s.snapshot.last_error = LastError {
                code: Some(ErrorCode::CarSessionError),
                origin: Some(ErrorOrigin::Engine),
            }
        });
    }
}
impl Drop for CarStatusSession {
    fn drop(&mut self) {
        self.publisher.update(Some(self.generation), |s| {
            s.session = false;
            s.headunit = None;
            s.audio = None;
            s.audio_pipeline = None;
            s.snapshot.links.car_usb = LinkState::Disconnected;
            s.snapshot.links.phone_session = LinkState::Disconnected;
            s.snapshot.displays = Displays::default();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn dimensions() -> Dimensions {
        Dimensions::observed(800, 480, Some(30), 160.0)
    }
    fn sample_headunit() -> HeadUnitDiagnosticsV1 {
        HeadUnitDiagnosticsV1 {
            schema_version: 1,
            car_observed_at: "2026-11-23T00:00:00Z".into(),
            displays: vec![],
            displays_truncated: false,
            hid_devices_count: 0,
            hid_devices_truncated: false,
            car_enabled: ControllerCapabilities::from_enabled(&[ControllerFeature::AltScreen]),
            phone_negotiated: None,
        }
    }
    #[test]
    fn headunit_capabilities_follow_car_generation_and_disconnect() {
        let source = RuntimeStatus::new();
        let reader = source.reader();
        assert!(reader.read_headunit(Duration::from_secs(60)).is_none());
        let first = source.publisher().car_connected(dimensions(), true);
        first.publish_headunit(sample_headunit());
        assert!(
            reader
                .read_headunit(Duration::from_secs(60))
                .unwrap()
                .snapshot
                .car_enabled
                .alt_screen
        );
        first.phone_negotiated(&[ControllerFeature::Hevc]);
        assert!(
            reader
                .read_headunit(Duration::from_secs(60))
                .unwrap()
                .snapshot
                .phone_negotiated
                .unwrap()
                .hevc
        );
        first.phone_disconnected();
        assert!(
            reader
                .read_headunit(Duration::from_secs(60))
                .unwrap()
                .snapshot
                .phone_negotiated
                .is_none()
        );
        let second = source.publisher().car_connected(dimensions(), false);
        assert!(reader.read_headunit(Duration::from_secs(60)).is_none());
        second.publish_headunit(sample_headunit());
        first.phone_negotiated(&[ControllerFeature::Hevc]); // stale generation cannot mutate new one
        drop(first);
        assert!(
            reader
                .read_headunit(Duration::from_secs(60))
                .unwrap()
                .snapshot
                .phone_negotiated
                .is_none()
        );
        drop(second);
        assert!(reader.read_headunit(Duration::from_secs(60)).is_none());
    }
    #[test]
    fn active_headunit_heartbeat_refreshes_observation_time_without_inventing_session() {
        let source = RuntimeStatus::new();
        let session = source.publisher().car_connected(dimensions(), false);
        session.publish_headunit(sample_headunit());
        let reader = source.reader();
        let before = reader.read_headunit(Duration::from_secs(60)).unwrap().snapshot;
        assert_eq!(before.car_observed_at, "2026-11-23T00:00:00Z");
        source.heartbeat();
        let after = reader.read_headunit(Duration::from_secs(60)).unwrap().snapshot;
        assert_ne!(after.car_observed_at, before.car_observed_at);
        assert_eq!(after.displays, before.displays);
        assert_eq!(after.car_enabled, before.car_enabled);
        drop(session);
        source.heartbeat();
        assert!(reader.read_headunit(Duration::from_secs(60)).is_none());
    }
    #[test]
    fn headunit_metadata_not_added_to_strict_status_v1_wire() {
        let source = RuntimeStatus::new();
        let session = source.publisher().car_connected(dimensions(), true);
        session.publish_headunit(sample_headunit());
        let v1 = source
            .reader()
            .read(Duration::from_secs(60))
            .to_json()
            .unwrap();
        assert!(!v1.contains("headunit"));
        assert!(!v1.contains("car_enabled"));
        assert!(!v1.contains("hid_devices"));
        source
            .publisher()
            .transport(LinkState::Disconnected, false, false);
        assert!(
            source
                .reader()
                .read_headunit(Duration::from_secs(60))
                .is_none()
        );
    }
    #[test]
    fn unusable_wall_clock_refuses_contract_serialization() {
        let source = RuntimeStatus::at(UNIX_EPOCH - Duration::from_secs(1), Instant::now());
        assert!(matches!(
            source.reader().read(Duration::ZERO).to_json(),
            Err(StatusEncodeError::InvalidClock)
        ));
        let mut bytes = Vec::with_capacity(1024);
        assert!(matches!(
            source.reader().read(Duration::ZERO).write_json(&mut bytes),
            Err(StatusEncodeError::InvalidClock)
        ));
        assert!(bytes.is_empty());
    }

    #[test]
    fn concurrent_slow_readers_get_consistent_latest_state_without_a_queue() {
        let source = RuntimeStatus::new();
        let publisher = source.publisher();
        let reader = source.reader();
        let worker = std::thread::spawn(move || {
            for _ in 0..1000 {
                let session = publisher.car_connected(dimensions(), true);
                session.observe(true, DisplayState::Active, DisplayState::Active);
                publisher.transport(LinkState::Disconnected, false, false);
            }
        });
        for _ in 0..1000 {
            let status = reader.read(Duration::from_secs(60));
            if status.snapshot.links.car_usb == LinkState::Disconnected {
                assert_eq!(status.snapshot.links.phone_session, LinkState::Disconnected);
                assert_eq!(status.snapshot.displays.negotiated, Dimensions::default());
            }
            assert!(status.to_json().unwrap().len() < 2048);
        }
        worker.join().unwrap();
        assert_eq!(reader.read(Duration::ZERO).snapshot.links.car_usb, LinkState::Disconnected);
    }

    #[test]
    fn explicit_phone_disconnect_clears_old_invitation_hint() {
        let source = RuntimeStatus::new();
        let read = source.reader();
        let publisher = source.publisher();
        let session = publisher.car_connected(dimensions(), true);
        publisher.transport(LinkState::Connected, true, false);
        session.observe(true, DisplayState::Active, DisplayState::Inactive);
        session.phone_disconnected();
        session.observe(false, DisplayState::Active, DisplayState::Inactive);
        assert_eq!(read.read(Duration::ZERO).snapshot.links.phone_session, LinkState::Disconnected);
        publisher.transport(LinkState::Connected, true, false);
        assert_eq!(read.read(Duration::ZERO).snapshot.links.phone_session, LinkState::Connecting);
    }

    #[test]
    fn timestamp_rollback_never_places_transition_after_capture() {
        let wall = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let mono = Instant::now();
        let source = RuntimeStatus::at(wall, mono);
        let publisher = source.publisher();
        publisher.update_at(None, wall, mono, |s| s.snapshot.links.car_usb = LinkState::Connecting);
        publisher.update_at(None, wall - Duration::from_secs(100), mono + Duration::from_secs(1), |_| {});
        let snapshot = source.reader().read(Duration::ZERO).snapshot;
        assert!(
            snapshot
                .source
                .last_transition_at
                .as_ref()
                .is_none_or(|t| t <= &snapshot.captured_at)
        );
    }

    /// Optional native-test fixture export for the independently owned v1 Python
    /// validator. No daemon, config read or hardware is required.
    #[test]
    fn runtime_contract_snapshots() {
        let source = RuntimeStatus::new();
        let reader = source.reader();
        let publisher = source.publisher();
        let mut snapshots = vec![("unknown", reader.read(Duration::from_secs(60)))];
        publisher.transport(LinkState::Connecting, false, false);
        snapshots.push(("connecting_car", reader.read(Duration::from_secs(60))));
        let session = publisher.car_connected(dimensions(), true);
        publisher.transport(LinkState::Connected, true, false);
        session.observe(false, DisplayState::Active, DisplayState::Inactive);
        snapshots.push(("connecting_phone", reader.read(Duration::from_secs(60))));
        session.observe(true, DisplayState::Active, DisplayState::Negotiated);
        snapshots.push(("cluster_setup", reader.read(Duration::from_secs(60))));
        session.observe(true, DisplayState::Inactive, DisplayState::Active);
        snapshots.push(("cluster_active_main_inactive", reader.read(Duration::from_secs(60))));
        snapshots.push((
            "stale",
            reader.read_at(Instant::now() + Duration::from_secs(61), Duration::from_secs(60)),
        ));
        session.phone_disconnected();
        session.observe(false, DisplayState::Active, DisplayState::Inactive);
        snapshots.push(("phone_disconnected", reader.read(Duration::from_secs(60))));
        drop(session);
        snapshots.push(("car_disconnected", reader.read(Duration::from_secs(60))));
        drop(source);
        snapshots.push(("unavailable", reader.read(Duration::from_secs(60))));
        let folder = std::env::var_os("CATPLAY_STATUS_FIXTURE_DIR").map(std::path::PathBuf::from);
        if let Some(folder) = folder.as_ref() {
            std::fs::create_dir_all(folder).unwrap();
        }
        for (name, snapshot) in snapshots {
            assert_eq!(
                snapshot.freshness,
                if name == "stale" { Freshness::Stale } else { Freshness::Fresh }
            );
            let json = snapshot.to_json().unwrap();
            let mut bytes = Vec::with_capacity(1024);
            snapshot.write_json(&mut bytes).unwrap();
            assert_eq!(bytes, json.as_bytes(), "writer output changes strict status-v1 JSON");
            assert!(json.len() < 2048);
            assert_eq!(serde_json::from_str::<serde_json::Value>(&json).unwrap()["schema_version"], 1);
            if let Some(folder) = folder.as_ref() {
                std::fs::write(folder.join(format!("{name}.json")), json).unwrap();
            }
        }
    }

    #[test]
    fn unknown_radio_and_acceptance_are_not_inferred_from_running_video() {
        let source = RuntimeStatus::new();
        let read = source.reader();
        assert_eq!(
            read.read(Duration::from_secs(60))
                .snapshot
                .source
                .availability,
            Availability::Unknown
        );
        let session = source.publisher().car_connected(dimensions(), true);
        session.observe(true, DisplayState::Active, DisplayState::Inactive);
        let s = read.read(Duration::from_secs(60)).snapshot;
        assert_eq!(s.links.phone_session, LinkState::Connected);
        assert_eq!(s.links.bluetooth, LinkState::Unknown);
        assert_eq!(s.links.wifi, LinkState::Unknown);
        assert_eq!(s.acceptance, Acceptance::default());
        assert_eq!(s.platform, Platform::default());
    }
    #[test]
    fn main_and_cluster_lifecycles_are_independent() {
        let source = RuntimeStatus::new();
        let read = source.reader();
        let session = source.publisher().car_connected(dimensions(), true);
        session.observe(true, DisplayState::Active, DisplayState::Negotiated);
        assert_eq!(read.read(Duration::ZERO).snapshot.displays.alternate, DisplayState::Negotiated);
        session.observe(true, DisplayState::Inactive, DisplayState::Active);
        let s = read.read(Duration::ZERO).snapshot;
        assert_eq!(s.displays.main, DisplayState::Inactive);
        assert_eq!(s.displays.alternate, DisplayState::Active);
        session.observe(false, DisplayState::Active, DisplayState::Inactive);
        assert_eq!(read.read(Duration::ZERO).snapshot.links.phone_session, LinkState::Disconnected);
        session.alternate_supported(false);
        session.observe(true, DisplayState::Active, DisplayState::Active);
        assert_eq!(read.read(Duration::ZERO).snapshot.displays.alternate, DisplayState::Unsupported);
    }
    #[test]
    fn old_session_cleanup_and_transport_restart_cannot_revive_stale_state() {
        let source = RuntimeStatus::new();
        let pub_ = source.publisher();
        let read = source.reader();
        let old = pub_.car_connected(dimensions(), true);
        let new = pub_.car_connected(dimensions(), true);
        new.observe(true, DisplayState::Active, DisplayState::Active);
        drop(old);
        assert_eq!(read.read(Duration::ZERO).snapshot.links.phone_session, LinkState::Connected);
        pub_.transport(LinkState::Disconnected, false, false);
        new.observe(true, DisplayState::Active, DisplayState::Active);
        let s = read.read(Duration::ZERO).snapshot;
        assert_eq!(s.links.phone_session, LinkState::Disconnected);
        assert_eq!(s.displays.negotiated, Dimensions::default());
    }
    #[test]
    fn source_drop_is_unavailable_and_late_events_are_ignored() {
        let source = RuntimeStatus::new();
        let read = source.reader();
        let pub_ = source.publisher();
        let session = pub_.car_connected(dimensions(), true);
        drop(source);
        session.observe(true, DisplayState::Active, DisplayState::Active);
        pub_.car_connected(dimensions(), true);
        pub_.transport(LinkState::Connected, true, false);
        let s = read.read(Duration::ZERO).snapshot;
        assert_eq!(s.source.availability, Availability::Unavailable);
        assert_eq!(s.links.car_usb, LinkState::Unavailable);
        assert_eq!(s.displays.main, DisplayState::Unknown);
    }
    #[test]
    fn polling_does_not_refresh_age_and_wall_clock_is_not_used_for_age() {
        let wall = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let mono = Instant::now();
        let source = RuntimeStatus::at(wall, mono);
        let read = source.reader();
        let first = read.read_at(mono + Duration::from_secs(61), Duration::from_secs(60));
        let second = read.read_at(mono + Duration::from_secs(62), Duration::from_secs(60));
        assert_eq!(first.freshness, Freshness::Stale);
        assert_eq!(first.snapshot.captured_at, second.snapshot.captured_at);
        source
            .publisher()
            .update_at(None, wall - Duration::from_secs(100), mono + Duration::from_secs(63), |_| {});
        assert_eq!(
            read.read_at(mono + Duration::from_secs(64), Duration::from_secs(60))
                .freshness,
            Freshness::Fresh
        );
    }
    #[test]
    fn invalid_capability_values_are_unknown_and_errors_are_closed_codes() {
        assert_eq!(Dimensions::observed(0, 99999, Some(999), f64::NAN), Dimensions::default());
        let source = RuntimeStatus::new();
        let read = source.reader();
        source
            .publisher()
            .transport(LinkState::Connected, true, false);
        assert_eq!(read.read(Duration::ZERO).snapshot.links.phone_session, LinkState::Connecting);
        source
            .publisher()
            .transport(LinkState::Unavailable, false, true);
        let json = read.read(Duration::ZERO).to_json().unwrap();
        assert!(json.contains("TRANSPORT_UNAVAILABLE"));
        assert!(json.len() < 2048);
        for forbidden in ["password", "passphrase", "ssid", "pin", "certificate", "device_name", "mac_address"] {
            assert!(!json.contains(forbidden), "forbidden field {forbidden}");
        }
    }
    #[test]
    fn stale_generation_cannot_inject_old_session_events() {
        let source = RuntimeStatus::new();
        let reader = source.reader();
        let publisher = source.publisher();
        let first = publisher.car_connected(Dimensions::default(), true);
        let second = publisher.car_connected(Dimensions::default(), false);
        let count = reader
            .read_events(Duration::from_secs(60))
            .snapshot
            .events
            .len();
        first.observe(true, DisplayState::Active, DisplayState::Inactive);
        first.failed();
        drop(first);
        assert_eq!(
            reader
                .read_events(Duration::from_secs(60))
                .snapshot
                .events
                .len(),
            count
        );
        second.observe(true, DisplayState::Active, DisplayState::Unsupported);
        let events = reader.read_events(Duration::from_secs(60)).snapshot.events;
        assert!(events.len() > count);
        assert_eq!(events.last().unwrap().state, crate::event_history::EventState::Active);
    }
    #[test]
    fn audio_source_has_actual_setup_and_event_lifecycle_only() {
        let runtime = RuntimeStatus::new();
        let reader = runtime.reader();
        assert!(reader.read_audio(Duration::from_secs(60)).is_none());
        let car = runtime
            .publisher()
            .car_connected(Dimensions::default(), false);
        let audio = car.begin_audio().expect("session created");
        let sample = reader.read_audio(Duration::from_secs(60)).unwrap().snapshot;
        assert_eq!(sample.stream, "starting");
        assert_eq!(sample.output_route, "unknown");
        assert_eq!(sample.sample_rate_hz, None);
        assert_eq!(sample.underruns, None);
        audio.started();
        assert_eq!(
            reader
                .read_audio(Duration::from_secs(60))
                .unwrap()
                .snapshot
                .stream,
            "starting"
        );
        audio.configured(48_000, 2);
        let sample = reader.read_audio(Duration::from_secs(60)).unwrap().snapshot;
        assert_eq!(sample.stream, "starting", "successful SETUP does not prove running audio");
        assert_eq!(sample.output_route, "headunit");
        assert_eq!(sample.sample_rate_hz, Some(48_000));
        audio.started();
        assert_eq!(
            reader
                .read_audio(Duration::from_secs(60))
                .unwrap()
                .snapshot
                .stream,
            "active"
        );
        audio.paused();
        assert_eq!(
            reader
                .read_audio(Duration::from_secs(60))
                .unwrap()
                .snapshot
                .stream,
            "stopped"
        );
        let extra = audio.clone();
        drop(audio);
        assert!(
            reader.read_audio(Duration::from_secs(60)).is_some(),
            "one clone dropping must not clear a live player"
        );
        drop(extra);
        assert!(
            reader.read_audio(Duration::from_secs(60)).is_none(),
            "last playback handle drop clears audio"
        );
    }

    #[test]
    fn old_audio_stream_or_car_generation_cannot_override_new_session() {
        let runtime = RuntimeStatus::new();
        let reader = runtime.reader();
        let car = runtime
            .publisher()
            .car_connected(Dimensions::default(), false);
        let previous = car.begin_audio().unwrap();
        previous.configured(44_100, 1);
        previous.started();
        let active = car.begin_audio().unwrap();
        active.configured(48_000, 2);
        previous.paused();
        drop(previous);
        let current = reader.read_audio(Duration::from_secs(60)).unwrap().snapshot;
        assert_eq!(current.stream, "starting");
        assert_eq!(current.sample_rate_hz, Some(48_000));
        active.started();
        car.phone_disconnected();
        assert!(
            reader.read_audio(Duration::from_secs(60)).is_none(),
            "disconnect drops current audio"
        );
        active.started();
        assert!(
            reader.read_audio(Duration::from_secs(60)).is_none(),
            "old events cannot revive disconnected phone"
        );
        let fresh = car.begin_audio().unwrap();
        fresh.configured(24_000, 1);
        drop(active);
        assert_eq!(
            reader
                .read_audio(Duration::from_secs(60))
                .unwrap()
                .snapshot
                .sample_rate_hz,
            Some(24_000)
        );
        drop(car);
        assert!(reader.read_audio(Duration::from_secs(60)).is_none());
        let car2 = runtime
            .publisher()
            .car_connected(Dimensions::default(), false);
        let second = car2.begin_audio().unwrap();
        second.configured(16_000, 1);
        fresh.started();
        drop(fresh);
        assert_eq!(
            reader
                .read_audio(Duration::from_secs(60))
                .unwrap()
                .snapshot
                .sample_rate_hz,
            Some(16_000)
        );
    }

    #[test]
    fn audio_reader_rejects_stale_heartbeat_and_engine_shutdown() {
        let runtime = RuntimeStatus::new();
        let reader = runtime.reader();
        let car = runtime
            .publisher()
            .car_connected(Dimensions::default(), false);
        let audio = car.begin_audio().unwrap();
        audio.configured(48_000, 2);
        std::thread::sleep(Duration::from_millis(2));
        assert_eq!(reader.read_audio(Duration::ZERO).unwrap().freshness, Freshness::Stale);
        runtime.heartbeat();
        assert_eq!(
            reader
                .read_audio(Duration::from_secs(60))
                .unwrap()
                .freshness,
            Freshness::Fresh
        );
        let timestamp = reader
            .read_audio(Duration::from_secs(60))
            .unwrap()
            .snapshot
            .sampled_at;
        assert!(timestamp.contains('T') && timestamp.ends_with('Z'));
        drop(runtime);
        assert!(reader.read_audio(Duration::from_secs(60)).is_none());
    }
    #[test]
    fn pipeline_read_tracks_real_worker_samples_and_does_not_refresh_on_heartbeat() {
        let runtime = RuntimeStatus::new();
        let reader = runtime.reader();
        assert!(
            reader
                .read_audio_pipeline(Duration::from_secs(60))
                .is_none()
        );
        let car = runtime
            .publisher()
            .car_connected(Dimensions::default(), false);
        let audio = car.begin_audio().unwrap();
        let observation = crate::audio_pipeline::QueueObservation {
            source_queued: 1920,
            output_queued: 960,
            source_capacity: 9600,
            output_capacity: 4800,
            source_overflow: 32,
            output_overflow: 0,
            transferred: 960,
            ready: true,
        };
        audio.observe_pipeline(observation);
        assert!(
            reader
                .read_audio_pipeline(Duration::from_secs(60))
                .is_none(),
            "no pipeline proof until actual car SETUP succeeds"
        );
        audio.configured(48000, 2);
        audio.observe_pipeline(observation);
        let first = reader.read_audio_pipeline(Duration::from_secs(60)).unwrap();
        assert_eq!(first.freshness, Freshness::Fresh);
        assert_eq!(first.snapshot.source_queued_ms, 20);
        assert_eq!(first.snapshot.output_queued_ms, 10);
        assert_eq!(first.snapshot.source_overflow_samples, 32);
        assert!(first.snapshot.transfer_ready);
        audio.observe_pipeline(crate::audio_pipeline::QueueObservation {
            transferred: 1920,
            ..observation
        });
        assert_eq!(
            reader
                .read_audio_pipeline(Duration::from_secs(60))
                .unwrap()
                .snapshot
                .transferred_timeline_samples,
            1920
        );
        std::thread::sleep(Duration::from_millis(3));
        runtime.heartbeat();
        assert_eq!(
            reader
                .read_audio_pipeline(Duration::ZERO)
                .unwrap()
                .freshness,
            Freshness::Stale,
            "fresh engine heartbeat must not claim a new PCM sample"
        );
        audio.stopped();
        assert!(
            reader
                .read_audio_pipeline(Duration::from_secs(60))
                .is_none()
        );
    }

    #[test]
    fn pipeline_is_cleared_on_replacement_and_stale_car_cannot_reanimate() {
        let runtime = RuntimeStatus::new();
        let reader = runtime.reader();
        let car = runtime
            .publisher()
            .car_connected(Dimensions::default(), false);
        let old = car.begin_audio().unwrap();
        old.configured(48000, 2);
        let sample = crate::audio_pipeline::QueueObservation {
            source_queued: 960,
            source_capacity: 9600,
            output_capacity: 4800,
            ..Default::default()
        };
        old.observe_pipeline(sample);
        assert!(
            reader
                .read_audio_pipeline(Duration::from_secs(60))
                .is_some()
        );
        let newer = car.begin_audio().unwrap();
        assert!(
            reader
                .read_audio_pipeline(Duration::from_secs(60))
                .is_none()
        );
        newer.configured(44100, 2);
        newer.observe_pipeline(sample);
        old.observe_pipeline(sample);
        drop(old);
        assert_eq!(
            reader
                .read_audio_pipeline(Duration::from_secs(60))
                .unwrap()
                .snapshot
                .sample_rate_hz,
            44100
        );
        drop(car);
        assert!(
            reader
                .read_audio_pipeline(Duration::from_secs(60))
                .is_none()
        );
        newer.observe_pipeline(sample);
        assert!(
            reader
                .read_audio_pipeline(Duration::from_secs(60))
                .is_none()
        );
    }
}

#[cfg(test)]
mod native_dashboard_link_tests {
    use super::*;
    use crate::ui::native_dashboard::presentation::PhoneState;
    #[test]
    fn native_dashboard_link_is_current_generation_only() {
        let runtime=RuntimeStatus::new();
        let publisher=runtime.publisher();
        let first=publisher.car_connected(Dimensions::default(),false);
        assert_eq!(first.phone_link(false),LinkState::Disconnected);
        publisher.transport(LinkState::Connected,true,false);
        assert_eq!(PhoneState::from_link(first.phone_link(false)),PhoneState::Connecting);
        assert_eq!(first.phone_link(true),LinkState::Connected);
        let second=publisher.car_connected(Dimensions::default(),false);
        assert_eq!(first.phone_link(true),LinkState::Unknown);
        publisher.transport(LinkState::Disconnected,false,false);
        assert_eq!(second.phone_link(false),LinkState::Unknown);
        assert_eq!(PhoneState::from_link(LinkState::Unavailable),PhoneState::Unknown);
    }
}
