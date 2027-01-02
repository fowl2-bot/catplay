use std::time::Duration;

use crate::{
    common::{AirPlayFeature, AirPlayStatus},
    modes::ChangeModes,
    msg::{
        AudioFormat, AudioType, CommandUpdateViewArea, ControllerFeature, DisplayFeature, ExtendedFeature, LimitedUIElement,
        PrimaryInputDevice, StreamType,
    },
    video::VideoViewRect,
};
use catplay_plist::{FlexBool, FlexU64, PlistByteArray, Value, plist_struct};
use catplay_plist::{Input, codec::Error};

plist_struct! {
    pub struct InfoMessage {
        pub qualifier: Option<Vec<String>>,
        #[plist(rename = "altScreenURLs")]
        pub alt_screen_urls: Option<Vec<String>>,
    }
}

plist_struct! {
    pub struct InfoMessageTxtAirPlayResponse {
        #[plist(rename = "txtAirPlay")]
        pub txt_airplay: PlistByteArray,
    }
}

plist_struct! {
    pub struct HevcInfo {}
}

plist_struct! {
    pub struct InfoMessageResponse {
        pub audio_formats: Vec<AudioFormatStruct>,
        pub audio_latencies: Vec<AudioLatency>,
        #[plist(rename = "bluetoothIDs", default)]
        pub bluetooth_ids: Vec<String>,
        #[plist(rename = "deviceID")]
        pub device_id: String,
        pub displays: Vec<Display>,
        #[plist(default)]
        pub extended_features: Vec<ExtendedFeature>,
        #[plist(deserialize_with = "crate::common::features::decode_airplay_feature")]
        pub features: AirPlayFeature,
        #[plist(default)]
        pub firmware_revision: String,
        #[plist(default)]
        pub hardware_revision: String,
        #[plist(default)]
        pub hid_devices: Vec<HidDevice>,
        #[plist(default)]
        pub hid_languages: Vec<String>,
        #[plist(default)]
        pub keep_alive_low_power: bool,
        #[plist(default)]
        pub keep_alive_send_stats_as_body: bool,
        #[plist(rename = "limitedUIElements", default)]
        pub limited_ui_elements: Vec<LimitedUIElement>,
        #[plist(rename = "limitedUI", default)]
        pub limited_ui: FlexBool,
        pub manufacturer: String,
        pub model: String,
        pub modes: ChangeModes,
        /// This must be set to "CarPlay"
        pub name: String,
        pub night_mode: Option<FlexBool>,
        pub oem_icon: Option<PlistByteArray>,
        #[plist(default)]
        pub oem_icons: Vec<OemIcon>,
        pub oem_icon_label: Option<String>,
        #[plist(default)]
        pub oem_icon_visible: FlexBool,
        #[plist(rename = "OSInfo")]
        pub os_info: Option<String>,
        /// 1.0
        pub protocol_version: Option<String>,
        #[plist(default)]
        pub right_hand_drive: FlexBool,
        /// SDK version
        pub source_version: String,

        #[plist(deserialize_with = "crate::common::features::decode_airplay_status")]
        pub status_flags: AirPlayStatus,

        // Modern CarPlay
        pub hevc_info: Option<HevcInfo>,
        /// Opaque playback-v2 capability dictionary (`videoPlaybackInfo`).
        ///
        /// Apple's playback schema is not fully captured; preserve the entire
        /// plist value (including unknown/future keys) when proxying between
        /// the car and the iPhone.
        #[plist(rename = "videoPlaybackInfo")]
        pub video_playback_info: Option<Value>
        // pub vehicle_information: VehicleInformation,
    }
}

plist_struct! {
    pub struct OemIcon {
        pub image_data: PlistByteArray,
        pub height_pixels: u32,
        pub width_pixels: u32,
        pub prerendered: FlexBool
    }
}

impl InfoMessageResponse {
    /// Whether this `/info` snapshot carries the structures required to safely
    /// declare an experimental controller feature towards the iPhone.
    ///
    /// Fails closed: a feature whose required structure is absent (or whose
    /// structures violate an iPhone validator rule) must not be enabled just
    /// because the car echoed its token.
    pub fn supports_experimental_feature(&self, feature: ControllerFeature) -> bool {
        match feature {
            // Token-only capability; no `/info` structure is required.
            ControllerFeature::H264Level51 => true,
            // The phone requires `hevcInfo` when `hevc` is negotiated.
            ControllerFeature::Hevc => self.hevc_info.is_some(),
            // The phone validator requires at least one display carrying
            // `cornerMasks`, and rejects `cornerMasks` together with a
            // `safeArea` in the same display's view areas, so one conflicting
            // display disqualifies the whole snapshot.
            ControllerFeature::CornerMasks => {
                let mut masked = self
                    .displays
                    .iter()
                    .filter(|display| display.corner_masks.as_ref().is_some_and(|value| value.to_bool()))
                    .peekable();
                masked.peek().is_some()
                    && masked.all(|display| !display.view_areas.iter().flatten().any(|area| area.safe_area.is_some()))
            }
            // Playback-v2 requires `/info videoPlaybackInfo`; the opaque value
            // is relayed unchanged while the feature is negotiated.
            ControllerFeature::VideoPlayback => self.video_playback_info.is_some(),
            // Deferred features are never eligible to be enabled here.
            _ => false,
        }
    }
}

fn deserialize_audio_stream_type(input: Input<'_>) -> Result<StreamType, Error> {
    crate::msg::streams::decode_stream_type(input)
}

fn deserialize_optional_audio_stream_type(input: Input<'_>) -> Result<Option<StreamType>, Error> {
    deserialize_audio_stream_type(input).map(Some)
}

plist_struct! {
    pub struct AudioFormatStruct {
        #[plist(default, with = "crate::msg::streams::audio_format_legacy::option")]
        pub audio_input_formats: Option<AudioFormat>,
        #[plist(default, with = "crate::msg::streams::audio_format_legacy::option")]
        pub audio_output_formats: Option<AudioFormat>,
        #[plist(rename = "type")]
        #[plist(deserialize_with = "deserialize_audio_stream_type")]
        pub stream_type: StreamType,
        /// Absent in v210.81
        pub audio_type: Option<AudioType>
    }
}

plist_struct! {
    pub struct AudioLatency {
        #[plist(rename = "type")]
        /// Absent in v210.81
        #[plist(default, deserialize_with = "deserialize_optional_audio_stream_type")]
        pub stream_type: Option<StreamType>,
        pub audio_type: Option<AudioType>,
        pub sr: Option<FlexU64>,
        pub ss: Option<FlexU64>,
        pub ch: Option<FlexU64>,
        pub input_latency_micros: Option<FlexU64>,
        pub output_latency_micros: Option<FlexU64>
    }
}

plist_struct! {
    pub struct Display {
        pub edid: Option<PlistByteArray>,
        #[plist(default, deserialize_with = "crate::msg::enums::decode_display_feature")]
        pub features: DisplayFeature,
        #[plist(rename = "maxFPS")]
        pub max_fps: Option<u32>,
        pub height_pixels: u32,
        pub width_pixels: u32,
        pub height_physical: u32,
        pub width_physical: u32,
        pub uuid: String,
        /// Absent in v210.81
        #[plist(deserialize_with = "crate::msg::enums::decode_optional_primary_input_device")]
        pub primary_input_device: Option<PrimaryInputDevice>,

        // Modern CarPlay (secondary displays such as an instrument cluster)
        pub uid: Option<String>,
        /// For example "Instrument Cluster".
        pub properties: Option<Vec<String>>,
        /// Stream type used to drive this display (`AltScreen` for secondary displays).
        #[plist(rename = "type", deserialize_with = "crate::msg::streams::decode_optional_stream_type")]
        pub stream_type: Option<StreamType>,
        #[plist(rename = "initialURL")]
        pub initial_url: Option<String>,
        pub zoom_factor: Option<f64>,
        /// Index into `view_areas` of the view area that is active when the session starts.
        pub initial_view_area: Option<u64>,
        /// Indices adjacent to the initial/active view area that may be switched to at runtime.
        /// Empty or absent means no runtime switching is declared.
        pub adjacent_view_areas: Option<Vec<u64>>,
        pub view_areas: Option<Vec<ViewArea>>,
        /// Set when the display has more than one view area to switch between.
        pub view_area_transition_control: Option<FlexBool>,
        pub corner_masks: Option<FlexBool>,
    }
}

// Rectangle within a view area in which CarPlay places important UI elements.
plist_struct! {
    pub struct SafeArea {
        pub origin_x_pixels: i32,
        pub origin_y_pixels: i32,
        pub width_pixels: i32,
        pub height_pixels: i32,
    }
}

/// Rectangle of one view area in display coordinates.
///
/// The runtime switch command carries only an index; this rectangle is what
/// the in-band `VideoConfig` view rect is matched against to confirm that the
/// phone actually adopted the requested area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewAreaRect {
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: i32,
    pub height: i32,
}

impl From<&ViewArea> for ViewAreaRect {
    fn from(area: &ViewArea) -> Self {
        Self {
            origin_x: area.origin_x_pixels,
            origin_y: area.origin_y_pixels,
            width: area.width_pixels,
            height: area.height_pixels,
        }
    }
}

impl ViewAreaRect {
    /// Convert the in-band screen-stream view rect. Returns `None` when a
    /// value cannot be represented in the signed display space.
    pub fn from_video_view_rect(rect: VideoViewRect) -> Option<Self> {
        Some(Self {
            origin_x: i32::try_from(rect.origin_x).ok()?,
            origin_y: i32::try_from(rect.origin_y).ok()?,
            width: i32::try_from(rect.width).ok()?,
            height: i32::try_from(rect.height).ok()?,
        })
    }

    pub fn contains(&self, other: &ViewAreaRect) -> bool {
        other.origin_x >= self.origin_x
            && other.origin_y >= self.origin_y
            && other.origin_x.saturating_add(other.width) <= self.origin_x.saturating_add(self.width)
            && other.origin_y.saturating_add(other.height) <= self.origin_y.saturating_add(self.height)
    }
}

/// Default animation envelope sent in `updateViewArea`. Apple's Simulator and
/// WWDC demo use 3000 ms; iOS honours the value literally (10 ms..10 s).
pub const DEFAULT_VIEW_AREA_ANIMATION_MILLIS: u32 = 3000;

/// Default quiet period before a requested area switch is emitted. Local
/// window geometry changes (drag/resize) arrive as a burst; only a stable
/// target is meaningful.
pub const DEFAULT_VIEW_AREA_SWITCH_DEBOUNCE: Duration = Duration::from_millis(150);

/// Why a runtime view-area switch was not emitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewAreaSwitchRejection {
    /// The `viewAreas` controller feature was not negotiated.
    NotNegotiated,
    /// No such declared view-area index.
    Undeclared(u64),
    /// The index is not adjacent to the currently advertised area.
    NotAdjacent(u64),
    /// This area is already active.
    AlreadyActive(u64),
    /// A different switch was sent and is still awaiting crop confirmation.
    TransitionInFlight(u64),
}

/// Result of offering a target to [`ViewAreaTransitionState::request`].
#[derive(Debug, Clone, PartialEq)]
pub enum ViewAreaSwitchDecision {
    /// Emit this command now.
    Send(CommandUpdateViewArea),
    /// Valid but still debouncing or deferred during a drag; `tick` may emit.
    Deferred,
    /// Never send this target.
    Rejected(ViewAreaSwitchRejection),
}

/// What the in-band screen-stream crop says about the declared areas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewAreaCropObservation {
    /// Crop matches a declared area and was adopted as active.
    Committed(u64),
    /// Crop matches the area we requested; the switch is confirmed.
    TransitionCommitted(u64),
    /// Crop does not match any declared area; keep the previous transform.
    Unmanaged,
    /// Same crop as the previous observation.
    Unchanged,
    /// Observation belongs to an older video generation.
    StaleGeneration,
}

#[derive(Debug, Clone, Copy)]
struct PendingViewAreaSwitch {
    target: u64,
    last_request_ms: u64,
}

/// Runtime state for one display's view-area switching.
///
/// Pure and time-injected: no clock, no I/O. It enforces the negotiated
/// feature, declared index, adjacency the phone was actually told, a debounce
/// window, drag deferral, a video-generation fence, and crop confirmation
/// before the active area (and therefore the touch/display transform) moves.
#[derive(Debug, Clone)]
pub struct ViewAreaTransitionState {
    display_uuid: String,
    declaration: ViewAreaDeclaration,
    negotiated: bool,
    active_index: u64,
    pending: Option<PendingViewAreaSwitch>,
    /// Target already sent, awaiting an in-band crop confirmation.
    in_flight: Option<u64>,
    observed: Option<ViewAreaRect>,
    generation: Option<u64>,
    animation_duration_millis: u32,
    debounce: Duration,
}

impl ViewAreaTransitionState {
    pub fn new(display_uuid: impl Into<String>, declaration: ViewAreaDeclaration) -> Result<Self, ViewAreaValidationError> {
        declaration.validate()?;
        Ok(Self {
            display_uuid: display_uuid.into(),
            active_index: declaration.initial_view_area,
            declaration,
            negotiated: false,
            pending: None,
            in_flight: None,
            observed: None,
            generation: None,
            animation_duration_millis: DEFAULT_VIEW_AREA_ANIMATION_MILLIS,
            debounce: DEFAULT_VIEW_AREA_SWITCH_DEBOUNCE,
        })
    }

    pub fn with_debounce(mut self, debounce: Duration) -> Self {
        self.debounce = debounce;
        self
    }

    pub fn with_animation_duration_millis(mut self, millis: u32) -> Self {
        self.animation_duration_millis = millis;
        self
    }

    pub fn declaration(&self) -> &ViewAreaDeclaration {
        &self.declaration
    }

    pub fn display_uuid(&self) -> &str {
        &self.display_uuid
    }

    pub fn negotiated(&self) -> bool {
        self.negotiated
    }

    pub fn set_negotiated(&mut self, negotiated: bool) {
        self.negotiated = negotiated;
        if !negotiated {
            self.pending = None;
            self.in_flight = None;
        }
    }

    pub fn active_index(&self) -> u64 {
        self.active_index
    }

    /// Rectangle committed for touch/display mapping. Changes only when an
    /// observed crop confirms a declared area.
    pub fn committed_rect(&self) -> ViewAreaRect {
        ViewAreaRect::from(&self.declaration.view_areas[self.active_index as usize])
    }

    pub fn observed_rect(&self) -> Option<ViewAreaRect> {
        self.observed
    }

    pub fn pending_target(&self) -> Option<u64> {
        self.pending.map(|p| p.target).or(self.in_flight)
    }

    /// Adjacency declared for `index`. The `/info` declaration carries one
    /// flat `adjacentViewAreas` list describing the initial area, so those
    /// edges are treated as undirected: a listed area is adjacent back to the
    /// initial area, and no other pair is declared adjacent. This is the
    /// complete policy for validation and for what `updateViewArea`
    /// advertises; it never widens after a confirmed switch.
    pub fn declared_adjacency(&self, index: u64) -> Vec<u64> {
        if index == self.declaration.initial_view_area {
            self.declaration.adjacent_view_areas.clone()
        } else if self.declaration.adjacent_view_areas.contains(&index) {
            vec![self.declaration.initial_view_area]
        } else {
            Vec::new()
        }
    }

    /// Bind to the current screen-stream generation. A different generation
    /// is a new video epoch: drop pending work and return to the declared
    /// initial area.
    pub fn set_generation(&mut self, generation: u64) {
        if self.generation == Some(generation) {
            return;
        }
        self.generation = Some(generation);
        self.pending = None;
        self.in_flight = None;
        self.observed = None;
        self.active_index = self.declaration.initial_view_area;
    }

    pub fn generation(&self) -> Option<u64> {
        self.generation
    }

    /// Abandon a switch that was sent but never confirmed (for example a
    /// timeout or an ownership change).
    pub fn abandon_in_flight(&mut self) {
        self.in_flight = None;
    }

    fn validate_target(&self, target: u64) -> Result<(), ViewAreaSwitchRejection> {
        if !self.negotiated {
            return Err(ViewAreaSwitchRejection::NotNegotiated);
        }
        if target >= self.declaration.view_areas.len() as u64 {
            return Err(ViewAreaSwitchRejection::Undeclared(target));
        }
        if target == self.active_index {
            return Err(ViewAreaSwitchRejection::AlreadyActive(target));
        }
        if !self.declared_adjacency(self.active_index).contains(&target) {
            return Err(ViewAreaSwitchRejection::NotAdjacent(target));
        }
        Ok(())
    }

    /// Explicit request (phone Dock button or user action): validate and emit
    /// immediately, without the local-geometry debounce.
    pub fn request_now(&mut self, target: u64) -> ViewAreaSwitchDecision {
        if let Err(rejection) = self.validate_target(target) {
            return ViewAreaSwitchDecision::Rejected(rejection);
        }
        if self.in_flight == Some(target) {
            return ViewAreaSwitchDecision::Deferred;
        }
        if let Some(in_flight) = self.in_flight {
            // Never supersede an unconfirmed command: a late crop for the old
            // target would otherwise be attributed to the new one.
            return ViewAreaSwitchDecision::Rejected(ViewAreaSwitchRejection::TransitionInFlight(in_flight));
        }
        self.pending = None;
        ViewAreaSwitchDecision::Send(self.emit(target))
    }

    /// Offer a geometry-driven target. `now_ms` is a monotonic millisecond
    /// timestamp; `dragging` defers emission while local window geometry is
    /// moving, and the target must stay stable for the debounce window.
    pub fn request(&mut self, target: u64, now_ms: u64, dragging: bool) -> ViewAreaSwitchDecision {
        if let Err(rejection) = self.validate_target(target) {
            return ViewAreaSwitchDecision::Rejected(rejection);
        }
        if self.in_flight == Some(target) {
            return ViewAreaSwitchDecision::Deferred;
        }
        if let Some(in_flight) = self.in_flight {
            // Only one unconfirmed transition may be outstanding.
            return ViewAreaSwitchDecision::Rejected(ViewAreaSwitchRejection::TransitionInFlight(in_flight));
        }

        match self.pending {
            Some(p) if p.target == target => {
                self.pending = Some(PendingViewAreaSwitch {
                    target,
                    last_request_ms: p.last_request_ms,
                });
                if dragging {
                    return ViewAreaSwitchDecision::Deferred;
                }
                if now_ms.saturating_sub(p.last_request_ms) >= self.debounce.as_millis() as u64 {
                    self.pending = None;
                    return ViewAreaSwitchDecision::Send(self.emit(target));
                }
                ViewAreaSwitchDecision::Deferred
            }
            _ => {
                // A new target restarts the quiet period.
                self.pending = Some(PendingViewAreaSwitch {
                    target,
                    last_request_ms: now_ms,
                });
                if !dragging && self.debounce.is_zero() {
                    self.pending = None;
                    return ViewAreaSwitchDecision::Send(self.emit(target));
                }
                ViewAreaSwitchDecision::Deferred
            }
        }
    }

    /// Emit a deferred switch once the target has been stable for the
    /// debounce window and the local geometry is no longer moving.
    pub fn tick(&mut self, now_ms: u64, dragging: bool) -> Option<CommandUpdateViewArea> {
        if dragging || self.in_flight.is_some() {
            return None;
        }
        let pending = self.pending?;
        if now_ms.saturating_sub(pending.last_request_ms) < self.debounce.as_millis() as u64 {
            return None;
        }
        self.pending = None;
        // A crop may have committed another area while this target waited;
        // re-validate against the current area's declared adjacency.
        if self.validate_target(pending.target).is_err() {
            return None;
        }
        Some(self.emit(pending.target))
    }

    fn emit(&mut self, target: u64) -> CommandUpdateViewArea {
        self.in_flight = Some(target);
        CommandUpdateViewArea {
            uuid: self.display_uuid.clone(),
            view_area_index: target as u32,
            animation_duration_millis: self.animation_duration_millis,
            adjacent_view_areas: Some(
                self.declared_adjacency(target)
                    .into_iter()
                    .map(|i| i as u32)
                    .collect(),
            ),
        }
    }

    /// Feed the in-band `VideoConfig` view rect. The active area (and thus the
    /// committed transform) changes only for a matching declared rectangle.
    pub fn observe_crop(&mut self, rect: VideoViewRect, generation: u64) -> ViewAreaCropObservation {
        if self.generation != Some(generation) {
            return ViewAreaCropObservation::StaleGeneration;
        }
        let Some(rect) = ViewAreaRect::from_video_view_rect(rect) else {
            return ViewAreaCropObservation::Unmanaged;
        };
        if self.observed == Some(rect) {
            return ViewAreaCropObservation::Unchanged;
        }
        self.observed = Some(rect);

        let matched = self
            .declaration
            .view_areas
            .iter()
            .position(|area| ViewAreaRect::from(area) == rect)
            .map(|index| index as u64);
        let Some(index) = matched else {
            return ViewAreaCropObservation::Unmanaged;
        };

        let was_in_flight = self.in_flight == Some(index);
        self.active_index = index;
        self.in_flight = None;
        if was_in_flight {
            ViewAreaCropObservation::TransitionCommitted(index)
        } else {
            ViewAreaCropObservation::Committed(index)
        }
    }
}

// Rectangle of the video stream in which CarPlay draws its UI. The pixel values are signed, because negative values
// have been observed in the safe area of some setups.
plist_struct! {
    pub struct ViewArea {
        pub origin_x_pixels: i32,
        pub origin_y_pixels: i32,
        pub width_pixels: i32,
        pub height_pixels: i32,
        pub safe_area: Option<SafeArea>,
        /// Edge on which CarPlay places the dock (for example, 1 is bottom and 2 is driver side).
        pub view_area_status_bar_edge: Option<u64>,
        /// Enables the in-CarPlay resize affordance for this area when true.
        /// Apple's SDK emits this key per area on the main display; the
        /// receiver remains the authority for the actual switch.
        pub view_area_transition_control: Option<FlexBool>,
    }
}

impl Display {
    pub fn dpi(&self) -> f32 {
        const FALLBACK_DPI: f32 = 160.0;
        const MIN_DPI: f32 = 60.0;
        const MAX_DPI: f32 = 300.0;

        let dpi = if self.width_physical > 0 && self.width_pixels > 0 {
            self.width_pixels as f32 / (self.width_physical as f32 / 25.4)
        } else {
            FALLBACK_DPI
        };

        dpi.clamp(MIN_DPI, MAX_DPI)
    }
}

/// Dual-gate for Phase 1 view-area declaration (catplay #629).
///
/// Both gates must be on before any view-area capability is advertised:
/// - env/setting gate: `CATPLAY_VIEW_AREAS_EXPERIMENTAL=1`
/// - explicit opt-in: caller provides explicit opt-in (`CATPLAY_VIEW_AREAS_EXPLICIT_OPT_IN=1` or code opt-in)
///
/// Default is off (both gates false).
pub const VIEW_AREA_DECLARATION_ENV: &str = "CATPLAY_VIEW_AREAS_EXPERIMENTAL";
pub const VIEW_AREA_DECLARATION_OPT_IN_ENV: &str = "CATPLAY_VIEW_AREAS_EXPLICIT_OPT_IN";

pub fn view_area_declaration_env_enabled() -> bool {
    matches!(std::env::var(VIEW_AREA_DECLARATION_ENV).as_deref(), Ok("1") | Ok("true"))
}

pub fn view_area_declaration_opt_in_env_enabled() -> bool {
    matches!(std::env::var(VIEW_AREA_DECLARATION_OPT_IN_ENV).as_deref(), Ok("1") | Ok("true"))
}

/// Pure dual-gate check. Both must be true.
pub fn view_area_declaration_gates_enabled(explicit_opt_in: bool, env_gate: bool) -> bool {
    explicit_opt_in && env_gate
}

/// Convenience: env gate AND (code opt-in OR explicit opt-in env).
pub fn view_area_declaration_enabled(explicit_opt_in: bool) -> bool {
    view_area_declaration_gates_enabled(
        explicit_opt_in || view_area_declaration_opt_in_env_enabled(),
        view_area_declaration_env_enabled(),
    )
}

#[derive(Debug, Clone, PartialEq)]
pub struct ViewAreaDeclaration {
    pub view_areas: Vec<ViewArea>,
    pub initial_view_area: u64,
    pub adjacent_view_areas: Vec<u64>,
    /// Per C15: enables the in-CarPlay resize affordance when true; receiver remains authority.
    /// Declared per display for the Phase 1 declaration.
    pub view_area_transition_control: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewAreaValidationError {
    Empty,
    InitialOutOfRange,
    AdjacentOutOfRange(u64),
    AdjacentContainsInitial(u64),
    DuplicateAdjacent(u64),
    OddOrNegative { field: &'static str, value: i32 },
    ZeroOrTooSmall { field: &'static str, value: i32 },
    SafeAreaOutOfBounds,
    SafeAreaOddOrNegative { field: &'static str, value: i32 },
    TargetOutOfRange(u64),
    TargetSameAsCurrent(u64),
}

fn validate_even_positive(name: &'static str, value: i32, min: i32) -> Result<(), ViewAreaValidationError> {
    if value < 0 || value % 2 != 0 {
        return Err(ViewAreaValidationError::OddOrNegative { field: name, value });
    }
    if value < min {
        return Err(ViewAreaValidationError::ZeroOrTooSmall { field: name, value });
    }
    Ok(())
}

fn validate_even_non_negative(name: &'static str, value: i32) -> Result<(), ViewAreaValidationError> {
    if value < 0 || value % 2 != 0 {
        return Err(ViewAreaValidationError::OddOrNegative { field: name, value });
    }
    Ok(())
}

impl ViewArea {
    pub fn validate(&self) -> Result<(), ViewAreaValidationError> {
        validate_even_non_negative("origin_x_pixels", self.origin_x_pixels)?;
        validate_even_non_negative("origin_y_pixels", self.origin_y_pixels)?;
        // C16: odd pixel values tear the session down; zero dimensions are invalid.
        // Minimum 2px (smallest even positive) is enforced defensively.
        validate_even_positive("width_pixels", self.width_pixels, 2)?;
        validate_even_positive("height_pixels", self.height_pixels, 2)?;
        if let Some(safe) = &self.safe_area {
            validate_even_non_negative("safe_area.origin_x_pixels", safe.origin_x_pixels)?;
            validate_even_non_negative("safe_area.origin_y_pixels", safe.origin_y_pixels)?;
            validate_even_positive("safe_area.width_pixels", safe.width_pixels, 2)?;
            validate_even_positive("safe_area.height_pixels", safe.height_pixels, 2)?;
            let origin_ok = safe.origin_x_pixels >= self.origin_x_pixels && safe.origin_y_pixels >= self.origin_y_pixels;
            let end_ok = safe.origin_x_pixels.saturating_add(safe.width_pixels) <= self.origin_x_pixels.saturating_add(self.width_pixels)
                && safe.origin_y_pixels.saturating_add(safe.height_pixels) <= self.origin_y_pixels.saturating_add(self.height_pixels);
            if !origin_ok || !end_ok {
                return Err(ViewAreaValidationError::SafeAreaOutOfBounds);
            }
        }
        Ok(())
    }
}

impl ViewAreaDeclaration {
    pub fn validate(&self) -> Result<(), ViewAreaValidationError> {
        if self.view_areas.is_empty() {
            return Err(ViewAreaValidationError::Empty);
        }
        let len = self.view_areas.len() as u64;
        if self.initial_view_area >= len {
            return Err(ViewAreaValidationError::InitialOutOfRange);
        }
        let mut seen = std::collections::BTreeSet::new();
        for &idx in &self.adjacent_view_areas {
            if idx >= len {
                return Err(ViewAreaValidationError::AdjacentOutOfRange(idx));
            }
            if idx == self.initial_view_area {
                return Err(ViewAreaValidationError::AdjacentContainsInitial(idx));
            }
            if !seen.insert(idx) {
                return Err(ViewAreaValidationError::DuplicateAdjacent(idx));
            }
        }
        for area in &self.view_areas {
            area.validate()?;
        }
        Ok(())
    }

    /// Returns true when `index` refers to a declared view area.
    pub fn contains_index(&self, index: u64) -> bool {
        index < self.view_areas.len() as u64
    }

    /// Returns true when `index` is declared as adjacent for runtime switching.
    pub fn is_declared_adjacent(&self, index: u64) -> bool {
        self.adjacent_view_areas.iter().any(|&v| v == index)
    }

    /// Validates a receiver->phone view-area switch target. The target must be a
    /// declared view-area index and must differ from `current_index`. This is the
    /// minimal unambiguous guard (C9/C17: indices select pre-declared areas;
    /// out-of-range is unsafe/undefined). Callers must also enforce negotiated
    /// feature gating, declaration validity, and session-specific transition policy
    /// before sending; this does not prove crop/transform confirmation.
    pub fn validate_switch_target(&self, target_index: u64, current_index: u64) -> Result<(), ViewAreaValidationError> {
        if !self.contains_index(target_index) {
            return Err(ViewAreaValidationError::TargetOutOfRange(target_index));
        }
        if target_index == current_index {
            return Err(ViewAreaValidationError::TargetSameAsCurrent(target_index));
        }
        Ok(())
    }
}

impl Display {
    /// Applies a validated view-area declaration when the dual gate is enabled.
    /// Returns `true` if the declaration was applied, `false` if gated off or invalid
    /// (fail closed to single-area / no declaration).
    pub fn apply_view_area_declaration(&mut self, declaration: &ViewAreaDeclaration, explicit_opt_in: bool) -> bool {
        self.apply_view_area_declaration_gated(declaration, view_area_declaration_enabled(explicit_opt_in))
    }

    /// Pure gate-injected form of [`Self::apply_view_area_declaration`].
    pub fn apply_view_area_declaration_gated(&mut self, declaration: &ViewAreaDeclaration, gate_enabled: bool) -> bool {
        if !gate_enabled {
            return false;
        }
        if declaration.validate().is_err() {
            // Fail closed to single-area: do not advertise an invalid declaration.
            self.clear_view_area_declaration();
            return false;
        }
        self.initial_view_area = Some(declaration.initial_view_area);
        self.adjacent_view_areas = Some(declaration.adjacent_view_areas.clone());
        // `viewAreaTransitionControl` belongs INSIDE each view area, not on the
        // display: Apple's `_AirPlayScreenDictSetViewAreas` emits it per area for
        // type-110 displays. Keep the display-level field only for proxying
        // what a head unit sent, never for our own declaration.
        let mut areas = declaration.view_areas.clone();
        for area in &mut areas {
            area.view_area_transition_control = Some(FlexBool::from(declaration.view_area_transition_control));
        }
        self.view_areas = Some(areas);
        self.view_area_transition_control = None;
        true
    }

    pub fn clear_view_area_declaration(&mut self) {
        self.initial_view_area = None;
        self.adjacent_view_areas = None;
        self.view_areas = None;
        self.view_area_transition_control = None;
    }
}

#[cfg(test)]
mod audio_format_tests {
    use super::*;
    use catplay_plist::{Dictionary, Value, from_bytes, from_value, from_xml_bytes, to_value, to_writer_binary, to_writer_xml};

    fn formats(input: Option<AudioFormat>, output: Option<AudioFormat>) -> AudioFormatStruct {
        AudioFormatStruct {
            audio_input_formats: input,
            audio_output_formats: output,
            stream_type: StreamType::MainAudio,
            audio_type: Some(AudioType::Default),
        }
    }

    fn round_trip(formats: &AudioFormatStruct) -> (AudioFormatStruct, AudioFormatStruct, AudioFormatStruct) {
        let mut binary = Vec::new();
        to_writer_binary(&mut binary, formats).unwrap();
        let from_binary: AudioFormatStruct = from_bytes(&binary).unwrap();

        let mut xml = Vec::new();
        to_writer_xml(&mut xml, formats).unwrap();
        let from_xml: AudioFormatStruct = from_xml_bytes(&xml).unwrap();

        let from_owned_value = from_value::<AudioFormatStruct>(&to_value(formats).unwrap()).unwrap();
        (from_binary, from_xml, from_owned_value)
    }

    #[test]
    fn honda_pilot_sdk_210_81_string_audio_numbers() {
        let entry = Value::Dictionary(Dictionary::from_iter([
            ("audioInputFormats", Value::from("54")),
            ("audioOutputFormats", Value::from("8054")),
            ("type", Value::from("100")),
        ]));
        let mut binary = Vec::new();
        to_writer_binary(&mut binary, &entry).unwrap();
        let decoded: AudioFormatStruct = from_bytes(&binary).unwrap();
        // Bits 0 and 1 are reserved and are truncated for numeric inputs too.
        assert_eq!(decoded.audio_input_formats.unwrap().bits(), 52);
        assert_eq!(decoded.audio_output_formats.unwrap().bits(), 8052);
        assert_eq!(decoded.stream_type, StreamType::MainAudio);

        let entry = Value::Dictionary(Dictionary::from_iter([
            ("inputLatencyMicros", Value::from("100000")),
            ("outputLatencyMicros", Value::from("100000")),
            ("sr", Value::from("48000")),
            ("ss", Value::from("16")),
            ("ch", Value::from("2")),
            ("type", Value::from("101")),
            ("audioType", Value::from("alert")),
        ]));
        binary.clear();
        to_writer_binary(&mut binary, &entry).unwrap();
        let decoded: AudioLatency = from_bytes(&binary).unwrap();
        assert_eq!(*decoded.input_latency_micros.unwrap(), 100000);
        assert_eq!(*decoded.output_latency_micros.unwrap(), 100000);
        assert_eq!(*decoded.sr.unwrap(), 48000);
        assert_eq!(*decoded.ss.unwrap(), 16);
        assert_eq!(*decoded.ch.unwrap(), 2);
        assert_eq!(decoded.stream_type, Some(StreamType::AltAudio));
        assert_eq!(decoded.audio_type, Some(AudioType::Alert));
    }

    #[test]
    fn info_audio_formats_round_trip_all_low_64_bits() {
        // Include bit 63 so the unsigned 64-bit wire value exceeds i64::MAX.
        let input = AudioFormat::PCM_48000_STEREO | AudioFormat::QC3_48000_5_1;
        let output = AudioFormat::PCM_44100_STEREO | AudioFormat::AAC_LC_48000_STEREO;
        let original = formats(Some(input), Some(output));

        let value = to_value(&original).unwrap();
        let Value::Dictionary(fields) = value else {
            panic!("expected dictionary");
        };
        assert_eq!(fields.get("audioInputFormats"), Some(&Value::from(input.bits() as u64)));
        assert_eq!(fields.get("audioOutputFormats"), Some(&Value::from(output.bits() as u64)));

        let (binary, xml, decoded_value) = round_trip(&original);
        for decoded in [binary, xml, decoded_value] {
            assert_eq!(decoded.audio_input_formats, Some(input));
            assert_eq!(decoded.audio_output_formats, Some(output));
        }

        // Values observed in the accessory's /info response.
        let response_entry = Value::Dictionary(Dictionary::from_iter([
            ("audioInputFormats", Value::from(84u64)),
            ("audioOutputFormats", Value::from(34_900u64)),
            ("type", Value::from(100u64)),
        ]));
        let decoded = from_value::<AudioFormatStruct>(&response_entry).unwrap();
        assert_eq!(decoded.audio_input_formats.unwrap().bits(), 84);
        assert_eq!(decoded.audio_output_formats.unwrap().bits(), 34_900);
        assert_eq!(decoded.stream_type, StreamType::MainAudio);
    }

    #[test]
    fn info_audio_formats_high_bits_emit_only_64_bit_wire_integer() {
        let high_only = AudioFormat::APAC_48000_STEREO;
        let original = formats(Some(high_only), Some(high_only));

        let value = to_value(&original).unwrap();
        let Value::Dictionary(fields) = value else {
            panic!("expected dictionary");
        };
        assert_eq!(fields.get("audioInputFormats"), Some(&Value::from(0u64)));
        assert_eq!(fields.get("audioOutputFormats"), Some(&Value::from(0u64)));

        let (binary, xml, decoded_value) = round_trip(&original);
        for decoded in [binary, xml, decoded_value] {
            assert_eq!(decoded.audio_input_formats, Some(AudioFormat::empty()));
            assert_eq!(decoded.audio_output_formats, Some(AudioFormat::empty()));
        }
    }

    #[test]
    fn info_audio_formats_combined_masks_preserve_low_bits_only() {
        let low = AudioFormat::PCM_48000_STEREO | AudioFormat::QC3_48000_5_1;
        let high = AudioFormat::APAC_48000_STEREO | AudioFormat::MP3_48000_STEREO | AudioFormat::APAC_48000_9_1_6;
        let original = formats(Some(low | high), Some(high | AudioFormat::PCM_44100_STEREO));

        let value = to_value(&original).unwrap();
        let Value::Dictionary(fields) = value else {
            panic!("expected dictionary");
        };
        assert_eq!(fields.get("audioInputFormats"), Some(&Value::from(low.bits() as u64)));
        assert_eq!(
            fields.get("audioOutputFormats"),
            Some(&Value::from(AudioFormat::PCM_44100_STEREO.bits() as u64))
        );

        let (binary, xml, decoded_value) = round_trip(&original);
        for decoded in [binary, xml, decoded_value] {
            assert_eq!(decoded.audio_input_formats, Some(low));
            assert_eq!(decoded.audio_output_formats, Some(AudioFormat::PCM_44100_STEREO));
        }
    }
}

#[cfg(test)]
mod oem_icon_tests {
    use super::*;
    use catplay_plist::{Value, from_bytes, to_value, to_writer_binary};

    #[test]
    fn modern_oem_icons_use_camelcase_wire_fields() {
        let icon = OemIcon {
            image_data: PlistByteArray::from([0x89, 0x50, 0x4e, 0x47]),
            height_pixels: 104,
            width_pixels: 104,
            prerendered: true.into(),
        };
        let Value::Dictionary(fields) = to_value(&icon).unwrap() else {
            panic!("expected an oem icon dictionary");
        };
        for key in ["imageData", "heightPixels", "widthPixels", "prerendered"] {
            assert!(fields.contains_key(key), "missing wire field {key}");
        }
        let mut wire = Vec::new();
        to_writer_binary(&mut wire, &icon).unwrap();
        let decoded: OemIcon = from_bytes(&wire).unwrap();
        assert_eq!(decoded.width_pixels, 104);
        assert_eq!(decoded.height_pixels, 104);
        assert!(decoded.prerendered.to_bool());
        assert_eq!(decoded.image_data.as_ref(), &[0x89, 0x50, 0x4e, 0x47]);
    }
}

#[cfg(test)]
mod display_tests {
    use super::*;
    use catplay_plist::{Dictionary, Value, from_bytes, to_writer_binary};

    #[test]
    fn info_request_round_trips_alt_screen_urls() {
        for urls in [
            None,
            Some(vec![]),
            Some(vec!["maps:/car/instrumentcluster", "maps:/car/instrumentcluster/map"]),
        ] {
            let mut fields = Dictionary::new();
            if let Some(values) = &urls {
                fields.insert(
                    "altScreenURLs".into(),
                    Value::Array(values.iter().map(|url| Value::from(*url)).collect()),
                );
            }
            let mut wire = Vec::new();
            to_writer_binary(&mut wire, &fields).unwrap();
            let request: InfoMessage = from_bytes(&wire).unwrap();
            assert_eq!(
                request.alt_screen_urls,
                urls.map(|values| values.into_iter().map(String::from).collect())
            );
            wire.clear();
            to_writer_binary(&mut wire, &request).unwrap();
            assert_eq!(from_bytes::<Value>(&wire).unwrap(), Value::Dictionary(fields));
        }
    }

    #[test]
    fn info_response_preserves_zero_primary_input_device_on_main_and_alt_displays() {
        let response = InfoMessageResponse {
            displays: vec![
                Display {
                    uuid: "main".into(),
                    ..Default::default()
                },
                Display {
                    uuid: "cluster".into(),
                    stream_type: Some(StreamType::AltScreen),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let Value::Dictionary(mut info) = catplay_plist::to_value(&response).unwrap() else {
            panic!("expected an info dictionary");
        };
        let Value::Array(displays) = info.get_mut("displays").unwrap() else {
            panic!("expected displays");
        };
        for display in displays.iter_mut() {
            let Value::Dictionary(display) = display else {
                panic!("expected a display dictionary");
            };
            display.insert("primaryInputDevice".into(), Value::from(0u64));
        }
        let expected_displays = Value::Array(displays.clone());
        // Audi MIB2 also sends this currently unmodeled field in /info.
        info.insert(
            "displayPanels".into(),
            Value::Array(vec![Value::Dictionary(Dictionary::from_iter([(
                "primaryInputDevice",
                Value::from(0u64),
            )]))]),
        );

        let mut binary = Vec::new();
        to_writer_binary(&mut binary, &Value::Dictionary(info)).unwrap();
        let decoded: InfoMessageResponse = from_bytes(&binary).unwrap();
        assert_eq!(decoded.displays.len(), 2);
        assert_eq!(decoded.displays[1].stream_type, Some(StreamType::AltScreen));
        for display in &decoded.displays {
            assert_eq!(display.primary_input_device.map(|input| input as u8), Some(0));
        }

        binary.clear();
        to_writer_binary(&mut binary, &decoded).unwrap();
        let Value::Dictionary(encoded) = from_bytes::<Value>(&binary).unwrap() else {
            panic!("expected an info dictionary");
        };
        assert_eq!(encoded.get("displays"), Some(&expected_displays));
    }

    #[test]
    fn primary_input_device_retains_known_values_default_and_strict_validation() {
        assert_eq!(PrimaryInputDevice::default(), PrimaryInputDevice::TouchScreen);
        assert_eq!(Display::default().primary_input_device, None);
        for (value, expected) in [
            (1u64, PrimaryInputDevice::TouchScreen),
            (2, PrimaryInputDevice::Touchpad),
            (3, PrimaryInputDevice::Knob),
        ] {
            let mut binary = Vec::new();
            to_writer_binary(&mut binary, &Value::from(value)).unwrap();
            assert_eq!(from_bytes::<PrimaryInputDevice>(&binary).unwrap(), expected);
            binary.clear();
            to_writer_binary(&mut binary, &expected).unwrap();
            assert_eq!(from_bytes::<Value>(&binary).unwrap(), Value::from(value));
        }
        for value in [4u64, 255] {
            let mut binary = Vec::new();
            to_writer_binary(&mut binary, &Value::from(value)).unwrap();
            assert!(from_bytes::<PrimaryInputDevice>(&binary).is_err());
        }
    }

    #[test]
    fn alt_display_round_trips_without_losing_keys() {
        // Values observed for the instrument cluster in the /info response of a VW MMX head unit.
        let safe_area = Value::Dictionary(Dictionary::from_iter([
            ("widthPixels", Value::from(320u64)),
            ("originXPixels", Value::from(240u64)),
            ("originYPixels", Value::from(60u64)),
            ("heightPixels", Value::from(340u64)),
        ]));
        let view_areas = Value::Array(vec![Value::Dictionary(Dictionary::from_iter([
            ("widthPixels", Value::from(800u64)),
            ("originXPixels", Value::from(0u64)),
            ("originYPixels", Value::from(0u64)),
            ("heightPixels", Value::from(480u64)),
            ("safeArea", safe_area),
        ]))]);
        let display_entry = Value::Dictionary(Dictionary::from_iter([
            ("widthPixels", Value::from(800u64)),
            ("heightPixels", Value::from(480u64)),
            ("widthPhysical", Value::from(240u64)),
            ("heightPhysical", Value::from(144u64)),
            ("features", Value::from(10u64)),
            ("maxFPS", Value::from(40u64)),
            ("primaryInputDevice", Value::from(3u64)),
            ("properties", Value::Array(vec!["Instrument Cluster".into()])),
            ("zoomFactor", Value::from(1.5)),
            ("initialViewArea", Value::from(0u64)),
            ("uid", "b7e6c5a0-2222-4000-8000-000000000002".into()),
            ("uuid", "b7e6c5a0-2222-4000-8000-000000000002".into()),
            ("initialURL", "maps:/car/instrumentcluster".into()),
            ("type", Value::from(111u64)),
            ("viewAreas", view_areas),
        ]));

        let mut binary = Vec::new();
        to_writer_binary(&mut binary, &display_entry).unwrap();
        let display: Display = from_bytes(&binary).unwrap();
        assert_eq!(display.stream_type, Some(StreamType::AltScreen));
        assert_eq!(display.primary_input_device, Some(PrimaryInputDevice::Knob));
        assert_eq!(display.properties, Some(vec!["Instrument Cluster".to_owned()]));

        // The display is proxied to the iPhone, so it must serialize to exactly what the car has sent.
        binary.clear();
        to_writer_binary(&mut binary, &display).unwrap();
        assert_eq!(from_bytes::<Value>(&binary).unwrap(), display_entry);
    }

    #[test]
    fn main_display_with_view_areas_round_trips_without_losing_keys() {
        // Keys that are reported for head units with a split screen, including a negative safe area width.
        let safe_area = Value::Dictionary(Dictionary::from_iter([
            ("widthPixels", Value::from(-10i64)),
            ("originXPixels", Value::from(0u64)),
            ("originYPixels", Value::from(0u64)),
            ("heightPixels", Value::from(720u64)),
        ]));
        let view_areas = Value::Array(vec![
            Value::Dictionary(Dictionary::from_iter([
                ("widthPixels", Value::from(1920u64)),
                ("originXPixels", Value::from(0u64)),
                ("originYPixels", Value::from(0u64)),
                ("heightPixels", Value::from(720u64)),
                ("viewAreaStatusBarEdge", Value::from(1u64)),
            ])),
            Value::Dictionary(Dictionary::from_iter([
                ("widthPixels", Value::from(1280u64)),
                ("originXPixels", Value::from(0u64)),
                ("originYPixels", Value::from(0u64)),
                ("heightPixels", Value::from(720u64)),
                ("safeArea", safe_area),
                ("viewAreaStatusBarEdge", Value::from(2u64)),
            ])),
        ]);
        let display_entry = Value::Dictionary(Dictionary::from_iter([
            ("widthPixels", Value::from(1920u64)),
            ("heightPixels", Value::from(720u64)),
            ("widthPhysical", Value::from(292u64)),
            ("heightPhysical", Value::from(110u64)),
            ("features", Value::from(2u64)),
            ("uuid", "e5f7a68d-7b0f-4305-984b-974f677a150b".into()),
            ("initialViewArea", Value::from(1u64)),
            ("viewAreas", view_areas),
            ("viewAreaTransitionControl", Value::Boolean(true)),
            ("cornerMasks", Value::Boolean(true)),
        ]));

        let mut binary = Vec::new();
        to_writer_binary(&mut binary, &display_entry).unwrap();
        let display: Display = from_bytes(&binary).unwrap();
        let view_areas = display.view_areas.as_ref().unwrap();
        assert_eq!(view_areas.len(), 2);
        assert_eq!(view_areas[0].safe_area, None);
        assert_eq!(view_areas[1].safe_area.as_ref().unwrap().width_pixels, -10);
        assert_eq!(view_areas[1].view_area_status_bar_edge, Some(2));

        binary.clear();
        to_writer_binary(&mut binary, &display).unwrap();
        assert_eq!(from_bytes::<Value>(&binary).unwrap(), display_entry);
    }

    #[test]
    fn main_display_does_not_gain_alt_display_keys() {
        let mut binary = Vec::new();
        to_writer_binary(&mut binary, &Display::default()).unwrap();
        let Value::Dictionary(display_entry) = from_bytes::<Value>(&binary).unwrap() else {
            panic!("expected a dictionary");
        };

        for key in [
            "uid",
            "properties",
            "type",
            "initialURL",
            "zoomFactor",
            "initialViewArea",
            "adjacentViewAreas",
            "viewAreas",
            "viewAreaTransitionControl",
            "cornerMasks",
        ] {
            assert!(display_entry.get(key).is_none(), "unexpected key {key}");
        }
    }

    fn sample_view_area(width: i32, height: i32, origin_x: i32, origin_y: i32) -> ViewArea {
        ViewArea {
            origin_x_pixels: origin_x,
            origin_y_pixels: origin_y,
            width_pixels: width,
            height_pixels: height,
            safe_area: Some(SafeArea {
                origin_x_pixels: origin_x,
                origin_y_pixels: origin_y,
                width_pixels: width,
                height_pixels: height,
            }),
            view_area_status_bar_edge: Some(0),
            view_area_transition_control: None,
        }
    }

    fn sample_declaration() -> ViewAreaDeclaration {
        ViewAreaDeclaration {
            view_areas: vec![sample_view_area(1920, 720, 0, 0), sample_view_area(1200, 720, 0, 0)],
            initial_view_area: 0,
            adjacent_view_areas: vec![1],
            view_area_transition_control: true,
        }
    }

    #[test]
    fn view_area_declaration_gates_are_off_by_default() {
        assert!(!view_area_declaration_gates_enabled(false, false));
        assert!(!view_area_declaration_gates_enabled(true, false));
        assert!(!view_area_declaration_gates_enabled(false, true));
        assert!(view_area_declaration_gates_enabled(true, true));
    }

    #[test]
    fn view_area_declaration_round_trips_with_adjacent_view_areas() {
        let decl = sample_declaration();
        decl.validate().unwrap();

        let mut display = Display {
            width_pixels: 1920,
            height_pixels: 720,
            width_physical: 292,
            height_physical: 110,
            features: crate::msg::DisplayFeature::default(),
            uuid: "e5f7a68d-7b0f-4305-984b-974f677a150b".into(),
            ..Default::default()
        };
        // Directly set fields as a gated-on declaration would.
        display.initial_view_area = Some(decl.initial_view_area);
        display.adjacent_view_areas = Some(decl.adjacent_view_areas.clone());
        display.view_areas = Some(decl.view_areas.clone());
        display.view_area_transition_control = Some(FlexBool::from(decl.view_area_transition_control));

        let mut binary = Vec::new();
        to_writer_binary(&mut binary, &display).unwrap();
        let Value::Dictionary(encoded) = from_bytes::<Value>(&binary).unwrap() else {
            panic!("expected a dictionary");
        };
        assert_eq!(encoded.get("initialViewArea"), Some(&Value::from(0u64)));
        assert_eq!(encoded.get("adjacentViewAreas"), Some(&Value::Array(vec![Value::from(1u64)])));
        assert_eq!(encoded.get("viewAreaTransitionControl"), Some(&Value::Boolean(true)));
        let Some(Value::Array(areas)) = encoded.get("viewAreas") else {
            panic!("expected viewAreas array");
        };
        assert_eq!(areas.len(), 2);
        let Value::Dictionary(area0) = &areas[0] else { panic!("area dict") };
        assert_eq!(area0.get("widthPixels"), Some(&Value::from(1920u64)));
        assert_eq!(area0.get("heightPixels"), Some(&Value::from(720u64)));
        assert_eq!(area0.get("originXPixels"), Some(&Value::from(0u64)));
        assert_eq!(area0.get("originYPixels"), Some(&Value::from(0u64)));
        let Some(Value::Dictionary(safe)) = area0.get("safeArea") else {
            panic!("safeArea")
        };
        assert_eq!(safe.get("widthPixels"), Some(&Value::from(1920u64)));
    }

    #[test]
    fn view_area_validation_rejects_odd_width_per_c16() {
        let mut decl = sample_declaration();
        decl.view_areas[1].width_pixels = 1201; // odd width
        let err = decl.validate().unwrap_err();
        assert!(matches!(
            err,
            ViewAreaValidationError::OddOrNegative {
                field: "width_pixels",
                value: 1201
            }
        ));
    }

    #[test]
    fn view_area_validation_rejects_odd_origin_and_height() {
        let mut area = sample_view_area(1920, 720, 0, 0);
        area.origin_x_pixels = 1;
        assert!(matches!(
            area.validate().unwrap_err(),
            ViewAreaValidationError::OddOrNegative {
                field: "origin_x_pixels",
                ..
            }
        ));
        let mut area = sample_view_area(1920, 720, 0, 0);
        area.height_pixels = 721;
        assert!(matches!(
            area.validate().unwrap_err(),
            ViewAreaValidationError::OddOrNegative {
                field: "height_pixels",
                ..
            }
        ));
    }

    #[test]
    fn view_area_validation_rejects_zero_or_negative_dimensions() {
        let area = sample_view_area(0, 720, 0, 0);
        assert!(matches!(
            area.validate().unwrap_err(),
            ViewAreaValidationError::ZeroOrTooSmall { field: "width_pixels", .. }
        ));
        let mut area = sample_view_area(1920, -2, 0, 0);
        area.height_pixels = -2;
        assert!(matches!(
            area.validate().unwrap_err(),
            ViewAreaValidationError::OddOrNegative {
                field: "height_pixels",
                ..
            }
        ));
    }

    #[test]
    fn view_area_validation_rejects_out_of_range_initial_and_adjacent() {
        let mut decl = sample_declaration();
        decl.initial_view_area = 2;
        assert!(matches!(decl.validate().unwrap_err(), ViewAreaValidationError::InitialOutOfRange));
        let mut decl = sample_declaration();
        decl.adjacent_view_areas = vec![9];
        assert!(matches!(
            decl.validate().unwrap_err(),
            ViewAreaValidationError::AdjacentOutOfRange(9)
        ));
        let mut decl = sample_declaration();
        decl.adjacent_view_areas = vec![0];
        assert!(matches!(
            decl.validate().unwrap_err(),
            ViewAreaValidationError::AdjacentContainsInitial(0)
        ));
    }

    #[test]
    fn view_area_validation_rejects_safe_area_out_of_bounds() {
        let mut area = sample_view_area(1920, 720, 0, 0);
        area.safe_area = Some(SafeArea {
            origin_x_pixels: 100,
            origin_y_pixels: 100,
            width_pixels: 2000,
            height_pixels: 700,
        });
        assert!(matches!(area.validate().unwrap_err(), ViewAreaValidationError::SafeAreaOutOfBounds));
    }

    #[test]
    fn apply_view_area_declaration_fails_closed_when_not_gated() {
        let mut display = Display {
            width_pixels: 1920,
            height_pixels: 720,
            width_physical: 292,
            height_physical: 110,
            features: crate::msg::DisplayFeature::default(),
            uuid: "main".into(),
            ..Default::default()
        };
        let decl = sample_declaration();
        // explicit_opt_in false and env gate is not set in test process => must not apply
        let applied = display.apply_view_area_declaration(&decl, false);
        assert!(!applied);
        assert!(display.view_areas.is_none());
        assert!(display.initial_view_area.is_none());
        assert!(display.adjacent_view_areas.is_none());
        assert!(display.view_area_transition_control.is_none());
    }

    #[test]
    fn clear_view_area_declaration_removes_all_fields() {
        let mut display = Display {
            width_pixels: 1920,
            height_pixels: 720,
            width_physical: 292,
            height_physical: 110,
            features: crate::msg::DisplayFeature::default(),
            uuid: "main".into(),
            ..Default::default()
        };
        let decl = sample_declaration();
        display.initial_view_area = Some(decl.initial_view_area);
        display.adjacent_view_areas = Some(decl.adjacent_view_areas.clone());
        display.view_areas = Some(decl.view_areas.clone());
        display.view_area_transition_control = Some(FlexBool::from(true));
        display.clear_view_area_declaration();
        assert!(display.view_areas.is_none());
        assert!(display.initial_view_area.is_none());
        assert!(display.adjacent_view_areas.is_none());
        assert!(display.view_area_transition_control.is_none());
    }

    #[test]
    fn switch_target_validation_rejects_out_of_range_and_same_index() {
        let decl = sample_declaration();
        assert!(decl.contains_index(0));
        assert!(decl.contains_index(1));
        assert!(!decl.contains_index(2));
        assert!(decl.is_declared_adjacent(1));
        assert!(!decl.is_declared_adjacent(0));

        assert_eq!(decl.validate_switch_target(1, 0), Ok(()));
        assert_eq!(decl.validate_switch_target(2, 0), Err(ViewAreaValidationError::TargetOutOfRange(2)));
        assert_eq!(
            decl.validate_switch_target(0, 0),
            Err(ViewAreaValidationError::TargetSameAsCurrent(0))
        );
    }
    fn three_area_declaration() -> ViewAreaDeclaration {
        ViewAreaDeclaration {
            view_areas: vec![
                sample_view_area(1920, 720, 0, 0),
                sample_view_area(1200, 720, 0, 0),
                sample_view_area(800, 480, 0, 0),
            ],
            initial_view_area: 0,
            adjacent_view_areas: vec![1, 2],
            view_area_transition_control: true,
        }
    }

    #[test]
    fn view_area_declaration_sets_transition_control_per_area() {
        let mut display = Display {
            width_pixels: 1920,
            height_pixels: 720,
            width_physical: 292,
            height_physical: 110,
            features: crate::msg::DisplayFeature::default(),
            uuid: "main".into(),
            ..Default::default()
        };
        assert!(display.apply_view_area_declaration_gated(&sample_declaration(), true));
        // Per public evidence the key belongs inside each area, not on the display.
        assert!(display.view_area_transition_control.is_none());
        for area in display.view_areas.as_ref().unwrap() {
            assert_eq!(area.view_area_transition_control, Some(FlexBool::from(true)));
        }
        let mut binary = Vec::new();
        to_writer_binary(&mut binary, &display).unwrap();
        let Value::Dictionary(encoded) = from_bytes::<Value>(&binary).unwrap() else {
            panic!("expected a dictionary");
        };
        assert!(encoded.get("viewAreaTransitionControl").is_none());
        let Some(Value::Array(areas)) = encoded.get("viewAreas") else {
            panic!("expected viewAreas");
        };
        for area in areas {
            let Value::Dictionary(area) = area else { panic!("area dict") };
            assert_eq!(area.get("viewAreaTransitionControl"), Some(&Value::Boolean(true)));
        }
    }

    #[test]
    fn view_area_switch_requires_negotiation_and_declared_adjacency() {
        let mut state = ViewAreaTransitionState::new("main", sample_declaration())
            .unwrap()
            .with_debounce(Duration::ZERO);
        assert_eq!(
            state.request(1, 0, false),
            ViewAreaSwitchDecision::Rejected(ViewAreaSwitchRejection::NotNegotiated)
        );
        state.set_negotiated(true);
        assert_eq!(
            state.request(0, 0, false),
            ViewAreaSwitchDecision::Rejected(ViewAreaSwitchRejection::AlreadyActive(0))
        );
        assert_eq!(
            state.request(2, 0, false),
            ViewAreaSwitchDecision::Rejected(ViewAreaSwitchRejection::Undeclared(2))
        );
        let ViewAreaSwitchDecision::Send(cmd) = state.request(1, 0, false) else {
            panic!("expected send");
        };
        assert_eq!(cmd.uuid, "main");
        assert_eq!(cmd.view_area_index, 1);
        assert_eq!(cmd.adjacent_view_areas, Some(vec![0]));
        assert_eq!(cmd.animation_duration_millis, DEFAULT_VIEW_AREA_ANIMATION_MILLIS);
        // A second request for the in-flight target is a no-op, never a duplicate.
        assert_eq!(state.request(1, 0, false), ViewAreaSwitchDecision::Deferred);
    }

    #[test]
    fn view_area_switch_debounces_and_coalesces_to_the_latest_target() {
        let mut state = ViewAreaTransitionState::new("main", three_area_declaration())
            .unwrap()
            .with_debounce(Duration::from_millis(100));
        state.set_negotiated(true);

        assert_eq!(state.request(1, 0, false), ViewAreaSwitchDecision::Deferred);
        // A newer target restarts the quiet window instead of emitting area 1.
        assert_eq!(state.request(2, 50, false), ViewAreaSwitchDecision::Deferred);
        assert_eq!(state.tick(120, false), None);
        let cmd = state.tick(150, false).expect("debounced switch");
        assert_eq!(cmd.view_area_index, 2);
        // Only area 2's declared adjacency (back to the initial area) is advertised.
        assert_eq!(cmd.adjacent_view_areas, Some(vec![0]));
        assert_eq!(state.pending_target(), Some(2));
        assert_eq!(state.active_index(), 0, "active area waits for the in-band crop");
    }

    #[test]
    fn view_area_switch_defers_while_dragging() {
        let mut state = ViewAreaTransitionState::new("main", sample_declaration())
            .unwrap()
            .with_debounce(Duration::from_millis(100));
        state.set_negotiated(true);

        assert_eq!(state.request(1, 0, true), ViewAreaSwitchDecision::Deferred);
        assert_eq!(state.tick(10_000, true), None, "no switch during drag");
        let cmd = state
            .tick(10_000, false)
            .expect("switch after drag settles");
        assert_eq!(cmd.view_area_index, 1);
    }

    #[test]
    fn view_area_transform_commits_only_on_matching_in_band_crop() {
        let mut state = ViewAreaTransitionState::new("main", sample_declaration())
            .unwrap()
            .with_debounce(Duration::ZERO);
        state.set_negotiated(true);
        state.set_generation(7);
        let initial = state.committed_rect();

        let ViewAreaSwitchDecision::Send(_) = state.request(1, 0, false) else {
            panic!("expected send");
        };
        assert_eq!(state.active_index(), 0);
        assert_eq!(state.committed_rect(), initial);

        // Intermediate/unmanaged crop: keep the committed transform.
        assert_eq!(
            state.observe_crop(
                VideoViewRect {
                    origin_x: 100,
                    origin_y: 0,
                    width: 1000,
                    height: 720
                },
                7
            ),
            ViewAreaCropObservation::Unmanaged
        );
        assert_eq!(state.active_index(), 0);
        assert_eq!(state.committed_rect(), initial);

        let target = ViewAreaRect::from(&state.declaration().view_areas[1]);
        assert_eq!(
            state.observe_crop(
                VideoViewRect {
                    origin_x: target.origin_x as u32,
                    origin_y: target.origin_y as u32,
                    width: target.width as u32,
                    height: target.height as u32,
                },
                7
            ),
            ViewAreaCropObservation::TransitionCommitted(1)
        );
        assert_eq!(state.active_index(), 1);
        assert_eq!(state.committed_rect(), target);
        // Adjacency now comes from the declared graph for area 1.
        assert_eq!(state.declared_adjacency(1), vec![0]);
    }

    #[test]
    fn view_area_switch_advertises_only_declared_adjacency() {
        // Three areas, but only area 1 is declared adjacent to the initial area.
        let mut declaration = three_area_declaration();
        declaration.adjacent_view_areas = vec![1];
        let mut state = ViewAreaTransitionState::new("main", declaration)
            .unwrap()
            .with_debounce(Duration::ZERO);
        state.set_negotiated(true);
        state.set_generation(1);

        assert_eq!(
            state.request(2, 0, false),
            ViewAreaSwitchDecision::Rejected(ViewAreaSwitchRejection::NotAdjacent(2))
        );
        let ViewAreaSwitchDecision::Send(cmd) = state.request(1, 0, false) else {
            panic!("expected send");
        };
        assert_eq!(cmd.adjacent_view_areas, Some(vec![0]), "only area 1's declared adjacency");

        // Confirm the switch: adjacency must not widen to area 2.
        let area1 = ViewAreaRect::from(&state.declaration().view_areas[1]);
        assert_eq!(
            state.observe_crop(
                VideoViewRect {
                    origin_x: area1.origin_x as u32,
                    origin_y: area1.origin_y as u32,
                    width: area1.width as u32,
                    height: area1.height as u32,
                },
                1
            ),
            ViewAreaCropObservation::TransitionCommitted(1)
        );
        assert_eq!(state.active_index(), 1);
        assert_eq!(state.declared_adjacency(1), vec![0]);
        assert_eq!(
            state.request(2, 0, false),
            ViewAreaSwitchDecision::Rejected(ViewAreaSwitchRejection::NotAdjacent(2)),
            "a confirmed switch must not widen adjacency"
        );
        let ViewAreaSwitchDecision::Send(cmd) = state.request(0, 0, false) else {
            panic!("expected send back to the initial area");
        };
        assert_eq!(cmd.adjacent_view_areas, Some(vec![1]), "declared adjacency of area 0");
    }

    #[test]
    fn unconfirmed_transition_cannot_be_superseded_by_another_target() {
        let mut state = ViewAreaTransitionState::new("main", three_area_declaration())
            .unwrap()
            .with_debounce(Duration::from_millis(100));
        state.set_negotiated(true);
        state.set_generation(5);

        let ViewAreaSwitchDecision::Send(first) = state.request_now(1) else {
            panic!("expected send");
        };
        assert_eq!(first.view_area_index, 1);
        assert_eq!(state.pending_target(), Some(1));

        // A different target must not replace the unconfirmed command.
        assert_eq!(
            state.request_now(2),
            ViewAreaSwitchDecision::Rejected(ViewAreaSwitchRejection::TransitionInFlight(1))
        );
        assert_eq!(
            state.request(2, 0, false),
            ViewAreaSwitchDecision::Rejected(ViewAreaSwitchRejection::TransitionInFlight(1))
        );
        assert_eq!(state.tick(10_000, false), None, "no overlapping command while unconfirmed");
        assert_eq!(state.pending_target(), Some(1));

        // The late crop for the in-flight target is attributed to it.
        let area1 = ViewAreaRect::from(&state.declaration().view_areas[1]);
        assert_eq!(
            state.observe_crop(
                VideoViewRect {
                    origin_x: area1.origin_x as u32,
                    origin_y: area1.origin_y as u32,
                    width: area1.width as u32,
                    height: area1.height as u32,
                },
                5
            ),
            ViewAreaCropObservation::TransitionCommitted(1)
        );
        assert_eq!(state.active_index(), 1);
        assert_eq!(state.pending_target(), None);

        // After confirmation, a new switch is accepted again.
        let ViewAreaSwitchDecision::Send(back) = state.request_now(0) else {
            panic!("expected send after confirmation");
        };
        assert_eq!(back.view_area_index, 0);
    }

    #[test]
    fn abandoning_an_unconfirmed_transition_allows_a_new_target() {
        let mut state = ViewAreaTransitionState::new("main", three_area_declaration())
            .unwrap()
            .with_debounce(Duration::ZERO);
        state.set_negotiated(true);
        let ViewAreaSwitchDecision::Send(_) = state.request_now(1) else {
            panic!("expected send");
        };
        assert_eq!(
            state.request_now(2),
            ViewAreaSwitchDecision::Rejected(ViewAreaSwitchRejection::TransitionInFlight(1))
        );
        // Timeout/ownership-change path: explicit abandonment, then retry.
        state.abandon_in_flight();
        let ViewAreaSwitchDecision::Send(cmd) = state.request_now(2) else {
            panic!("expected send after abandonment");
        };
        assert_eq!(cmd.view_area_index, 2);
        assert_eq!(cmd.adjacent_view_areas, Some(vec![0]));
    }

    #[test]
    fn view_area_crop_observations_are_generation_fenced() {
        let mut state = ViewAreaTransitionState::new("main", sample_declaration())
            .unwrap()
            .with_debounce(Duration::ZERO);
        state.set_negotiated(true);
        state.set_generation(1);
        let area1 = ViewAreaRect::from(&state.declaration().view_areas[1]);
        let rect = VideoViewRect {
            origin_x: area1.origin_x as u32,
            origin_y: area1.origin_y as u32,
            width: area1.width as u32,
            height: area1.height as u32,
        };
        assert_eq!(state.observe_crop(rect, 2), ViewAreaCropObservation::StaleGeneration);
        assert_eq!(state.active_index(), 0);
        // A new video epoch returns to the declared initial area and drops pending work.
        state.set_generation(2);
        assert_eq!(state.active_index(), 0);
        assert_eq!(state.pending_target(), None);
        assert_eq!(state.observe_crop(rect, 2), ViewAreaCropObservation::Committed(1));
    }

    #[test]
    fn view_area_rect_converts_and_contains_video_view_rect() {
        let rect = VideoViewRect {
            origin_x: 10,
            origin_y: 20,
            width: 100,
            height: 50,
        };
        let area = ViewAreaRect::from_video_view_rect(rect).unwrap();
        assert_eq!(
            area,
            ViewAreaRect {
                origin_x: 10,
                origin_y: 20,
                width: 100,
                height: 50
            }
        );
        assert!(area.contains(&ViewAreaRect {
            origin_x: 20,
            origin_y: 30,
            width: 10,
            height: 10
        }));
        assert!(!area.contains(&ViewAreaRect {
            origin_x: 0,
            origin_y: 30,
            width: 10,
            height: 10
        }));
        assert!(!area.contains(&ViewAreaRect {
            origin_x: 100,
            origin_y: 30,
            width: 20,
            height: 10
        }));
    }
}

plist_struct! {
    pub struct HidDevice {
        #[plist(rename = "displayUUID")]
        pub display_uuid: String,
        pub hid_country_code: Option<u16>,
        pub hid_descriptor: PlistByteArray,
        #[plist(rename = "hidProductID")]
        pub hid_product_id: Option<u32>,
        #[plist(rename = "hidVendorID")]
        pub hid_vendor_id: Option<u16>,
        pub name: String,
        pub uuid: String,
    }
}

#[cfg(test)]
mod video_playback_info_tests {
    use super::*;
    use catplay_plist::{Dictionary, Value, from_bytes, to_value, to_writer_binary};

    #[test]
    fn video_playback_info_round_trip_preserves_unknown_future_keys() {
        let info_value = Value::Dictionary(Dictionary::from_iter([
            ("videoPlaybackAllowed", Value::from(true)),
            ("featuresEx", Value::Data(vec![0, 1, 2, 3])),
            ("supportsOverlayUI", Value::from(true)),
            ("futureNested", Value::Dictionary(Dictionary::from_iter([
                ("flag", Value::from(false)),
                ("version", Value::from(99u64)),
                ("list", Value::Array(vec![Value::from("a"), Value::from(7u64)])),
            ]))),
        ]));
        let response = InfoMessageResponse {
            video_playback_info: Some(info_value.clone()),
            ..Default::default()
        };

        let Value::Dictionary(fields) = to_value(&response).unwrap() else {
            panic!("expected info dictionary");
        };
        assert_eq!(fields.get("videoPlaybackInfo"), Some(&info_value));

        let mut wire = Vec::new();
        to_writer_binary(&mut wire, &response).unwrap();
        let decoded: InfoMessageResponse = from_bytes(&wire).unwrap();
        assert_eq!(decoded.video_playback_info, Some(info_value.clone()));

        // Unknown keys are not rejected or dropped on a second encode.
        let mut rewritten = Vec::new();
        to_writer_binary(&mut rewritten, &decoded).unwrap();
        let decoded_again: InfoMessageResponse = from_bytes(&rewritten).unwrap();
        assert_eq!(decoded_again.video_playback_info, Some(info_value));
    }

    #[test]
    fn absent_video_playback_info_does_not_emit_the_key() {
        let response = InfoMessageResponse::default();
        let Value::Dictionary(fields) = to_value(&response).unwrap() else {
            panic!("expected info dictionary");
        };
        assert!(!fields.contains_key("videoPlaybackInfo"));
    }
}
