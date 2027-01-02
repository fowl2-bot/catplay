//! Pure, bounded, privacy-safe formatting for native split-screen widget cards.
//!
//! One [`WidgetCardContent`] is the complete text/progress model a renderer
//! draws for a card in [`WidgetStripPager`]. Formatting is pure and
//! zero-panic: every dynamic string is sanitized (control and hidden bidi
//! characters removed, whitespace normalized) and capped on a UTF-8 character
//! boundary, progress ratios are finite and clamped to `0.0..=1.0`, and empty
//! or absent snapshots become clean fallback cards.
//!
//! Free-form data (track text, caller labels, road names, carrier names) is
//! always capped and never printed by [`fmt::Debug`]. Phone-like caller labels
//! are additionally masked so a raw number does not end up on screen.
//!
//! This module has no clocks, threads, atomics or I/O. The caller supplies the
//! current Unix time for call duration and EV battery capacity for arrival
//! percentage; missing inputs simply omit those derived fields.

use std::fmt;
use std::time::UNIX_EPOCH;

use catplay_carplay::album_art::AlbumArtSnapshot;
use catplay_carplay::call_state::{CallDirection, CallStateSnapshot, CallStatus};
use catplay_carplay::comms_status::{CommsStatusSnapshot, MAX_SIGNAL_BARS, RegistrationStatus};
use catplay_carplay::device_time::DeviceTimeSnapshot;
use catplay_carplay::now_playing::{NowPlayingSnapshot, PlaybackState};
use catplay_carplay::power_status::{ChargingState, PowerStatusSnapshot};
use catplay_carplay::route_guidance::RouteGuidanceSnapshot;
use catplay_carplay::vehicle_status::{Gear, VehicleData, VehicleDataSource, format_vehicle_widget};
use catplay_csm::msg::{DistanceDisplayUnits, ManeuverType, RouteGuidanceState};
use catplay_raster::split_screen::SplitRect;
use catplay_raster::widget_strip::{MAX_CARDS_PER_PAGE, WidgetKind, WidgetStripPager};

/// Maximum UTF-8 bytes in a card title.
pub const MAX_TITLE_BYTES: usize = 24;
/// Maximum UTF-8 bytes in a card primary line.
pub const MAX_PRIMARY_BYTES: usize = 64;
/// Maximum UTF-8 bytes in a card secondary line.
pub const MAX_SECONDARY_BYTES: usize = 96;
/// Maximum UTF-8 bytes in a card badge.
pub const MAX_BADGE_BYTES: usize = 32;
/// Maximum UTF-8 bytes in any single card field.
pub const MAX_CARD_TEXT_BYTES: usize = MAX_SECONDARY_BYTES;

/// Compact drawing model for one widget card.
#[derive(Clone, Default, PartialEq)]
pub struct WidgetCardContent {
    pub title: String,
    pub primary: String,
    pub secondary: String,
    pub badge: String,
    pub progress: Option<f32>,
}

impl WidgetCardContent {
    /// Build a bounded card. Every text field is sanitized and capped, and a
    /// non-finite progress is dropped rather than leaking NaN/Inf to a renderer.
    pub fn new(
        title: impl AsRef<str>,
        primary: impl AsRef<str>,
        secondary: impl AsRef<str>,
        badge: impl AsRef<str>,
        progress: Option<f32>,
    ) -> Self {
        Self {
            title: bounded_text(title.as_ref(), MAX_TITLE_BYTES),
            primary: bounded_text(primary.as_ref(), MAX_PRIMARY_BYTES),
            secondary: bounded_text(secondary.as_ref(), MAX_SECONDARY_BYTES),
            badge: bounded_text(badge.as_ref(), MAX_BADGE_BYTES),
            progress: clamp_progress(progress),
        }
    }

    /// Lines in drawing order: title, primary, secondary, badge.
    pub fn draw_lines(&self) -> [&str; 4] {
        [&self.title, &self.primary, &self.secondary, &self.badge]
    }

    /// True when all visible fields are empty and no progress bar is set.
    pub fn is_empty(&self) -> bool {
        self.title.is_empty() && self.primary.is_empty() && self.secondary.is_empty() && self.badge.is_empty() && self.progress.is_none()
    }

    /// Bounded total text bytes across all fields.
    pub fn text_bytes(&self) -> usize {
        self.title.len() + self.primary.len() + self.secondary.len() + self.badge.len()
    }
}

impl fmt::Debug for WidgetCardContent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redact = |value: &str| (!value.is_empty()).then_some("<redacted>");
        f.debug_struct("WidgetCardContent")
            .field("title", &redact(&self.title))
            .field("primary", &redact(&self.primary))
            .field("secondary", &redact(&self.secondary))
            .field("badge", &redact(&self.badge))
            .field("progress", &self.progress)
            .finish()
    }
}

/// Card content together with the pager slot it belongs to.
#[derive(Clone, PartialEq)]
pub struct WidgetCard {
    pub kind: WidgetKind,
    pub rect: SplitRect,
    pub content: WidgetCardContent,
    /// In-memory album art for the Media / Now Playing card. Raw bytes are
    /// never printed by `Debug`; the renderer decodes it through the bounded
    /// thumbnail cache.
    pub album_art: Option<AlbumArtSnapshot>,
}

impl fmt::Debug for WidgetCard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WidgetCard")
            .field("kind", &self.kind)
            .field("rect", &self.rect)
            .field("content", &self.content)
            .field("album_art", &self.album_art)
            .finish()
    }
}

/// True for the Now Playing cards that may display album artwork.
pub fn supports_album_art(kind: WidgetKind) -> bool {
    matches!(kind, WidgetKind::Media | WidgetKind::Audio)
}

/// One rendered page of cards from [`WidgetStripPager`]. `cards.len()` is at
/// most [`MAX_CARDS_PER_PAGE`].
#[derive(Clone, PartialEq)]
pub struct WidgetCardPage {
    pub page: usize,
    pub page_count: usize,
    pub cards: Vec<WidgetCard>,
}

impl fmt::Debug for WidgetCardPage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WidgetCardPage")
            .field("page", &self.page)
            .field("page_count", &self.page_count)
            .field("cards", &self.cards)
            .finish()
    }
}

/// Snapshots a widget strip formats from. Every field is optional: absent or
/// empty data produces a fallback card, never a panic.
#[derive(Clone, Default, Debug)]
pub struct WidgetCardContext {
    pub now_playing: Option<NowPlayingSnapshot>,
    pub route: Option<RouteGuidanceSnapshot>,
    pub call: Option<CallStateSnapshot>,
    pub power: Option<PowerStatusSnapshot>,
    pub comms: Option<CommsStatusSnapshot>,
    pub vehicle: Option<VehicleData>,
    pub device_time: Option<DeviceTimeSnapshot>,
    /// Simple link availability; `None` when unknown.
    pub link_connected: Option<bool>,
    /// Current Unix time in seconds, used only for active call duration.
    pub now_unix_secs: Option<u64>,
    /// Usable battery capacity in Wh, used to turn an EV arrival Wh value into
    /// a percentage. When absent, arrivals above 100 are shown as kWh.
    pub ev_battery_capacity_wh: Option<u32>,
    /// In-memory artwork for the Media / Now Playing card. `None` keeps the
    /// existing clean text-only card.
    pub album_art: Option<AlbumArtSnapshot>,
}

impl WidgetCardContext {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_now_playing(mut self, snapshot: NowPlayingSnapshot) -> Self {
        self.now_playing = Some(snapshot);
        self
    }

    pub fn with_route(mut self, snapshot: RouteGuidanceSnapshot) -> Self {
        self.route = Some(snapshot);
        self
    }

    pub fn with_call(mut self, snapshot: CallStateSnapshot) -> Self {
        self.call = Some(snapshot);
        self
    }

    pub fn with_power(mut self, snapshot: PowerStatusSnapshot) -> Self {
        self.power = Some(snapshot);
        self
    }

    pub fn with_comms(mut self, snapshot: CommsStatusSnapshot) -> Self {
        self.comms = Some(snapshot);
        self
    }

    pub fn with_vehicle(mut self, snapshot: VehicleData) -> Self {
        self.vehicle = Some(snapshot);
        self
    }

    pub fn with_device_time(mut self, snapshot: DeviceTimeSnapshot) -> Self {
        self.device_time = Some(snapshot);
        self
    }

    pub fn with_link_connected(mut self, connected: bool) -> Self {
        self.link_connected = Some(connected);
        self
    }

    pub fn with_now_unix_secs(mut self, now_unix_secs: u64) -> Self {
        self.now_unix_secs = Some(now_unix_secs);
        self
    }

    pub fn with_ev_battery_capacity_wh(mut self, capacity_wh: u32) -> Self {
        self.ev_battery_capacity_wh = Some(capacity_wh);
        self
    }

    pub fn with_album_art(mut self, snapshot: AlbumArtSnapshot) -> Self {
        self.album_art = Some(snapshot);
        self
    }
}

/// Format the card for one [`WidgetKind`].
pub fn format_widget_card(kind: WidgetKind, ctx: &WidgetCardContext) -> WidgetCardContent {
    match kind {
        WidgetKind::Clock => clock_card(ctx.device_time.as_ref()),
        WidgetKind::Link => link_card(ctx.link_connected),
        WidgetKind::Audio => audio_card(ctx.now_playing.as_ref()),
        WidgetKind::Media => media_card(ctx.now_playing.as_ref()),
        WidgetKind::Network => comms_card(ctx.comms.as_ref()),
        WidgetKind::Call => call_card(ctx.call.as_ref(), ctx.now_unix_secs),
        WidgetKind::Route => route_guidance_card(ctx.route.as_ref(), ctx.ev_battery_capacity_wh),
        WidgetKind::Battery => power_card(ctx.power.as_ref()),
        WidgetKind::Vehicle => vehicle_card(ctx.vehicle.as_ref()),
    }
}

/// Format a slice of widget kinds in order, bounded to the pager's maximum.
pub fn format_widget_cards(kinds: &[WidgetKind], ctx: &WidgetCardContext) -> Vec<WidgetCardContent> {
    kinds
        .iter()
        .take(catplay_raster::widget_strip::MAX_WIDGET_KINDS)
        .map(|&kind| format_widget_card(kind, ctx))
        .collect()
}

/// Format every card on the pager's current page with its slot rectangle.
pub fn format_pager_page(pager: &WidgetStripPager, ctx: &WidgetCardContext) -> WidgetCardPage {
    let mut cards = Vec::with_capacity(pager.card_rects().len().min(MAX_CARDS_PER_PAGE));
    for card in pager.card_rects().iter().take(MAX_CARDS_PER_PAGE) {
        cards.push(WidgetCard {
            kind: card.kind,
            rect: card.rect,
            content: format_widget_card(card.kind, ctx),
            album_art: supports_album_art(card.kind)
                .then(|| ctx.album_art.clone())
                .flatten(),
        });
    }
    WidgetCardPage {
        page: pager.page(),
        page_count: pager.page_count(),
        cards,
    }
}

/// Clamp a progress ratio to `0.0..=1.0`; non-finite values become `None`.
pub fn clamp_progress(progress: Option<f32>) -> Option<f32> {
    progress
        .filter(|value| value.is_finite())
        .map(|value| value.clamp(0.0, 1.0))
}

/// Playback progress ratio, clamped to `0.0..=1.0`.
pub fn playback_progress(elapsed_ms: Option<u32>, duration_ms: Option<u32>) -> Option<f32> {
    let duration = duration_ms?;
    if duration == 0 {
        return None;
    }
    let elapsed = elapsed_ms?;
    clamp_progress(Some(elapsed as f32 / duration as f32))
}

/// Sanitize a single-line string and cap it on a UTF-8 character boundary.
pub fn bounded_text(raw: &str, max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(raw.len().min(max_bytes));
    let mut pending_space = false;
    for c in raw.chars() {
        if c.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if c.is_control() || is_hidden(c) {
            continue;
        }
        if pending_space {
            if out.len() + 1 > max_bytes {
                break;
            }
            out.push(' ');
            pending_space = false;
        }
        if out.len() + c.len_utf8() > max_bytes {
            break;
        }
        out.push(c);
    }
    let kept = out.trim_end_matches([' ', '\u{200C}', '\u{200D}']).len();
    let mut kept = kept.min(out.len());
    while kept > 0 && !out.is_char_boundary(kept) {
        kept -= 1;
    }
    out.truncate(kept);
    if out.chars().all(|c| matches!(c, '\u{200C}' | '\u{200D}')) {
        out.clear();
    }
    out
}

/// Invisible characters that can reorder or hide text. ZWJ and ZWNJ stay so
/// emoji and scripts that need them keep working.
fn is_hidden(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{E0000}'..='\u{E007F}'
    )
}

/// Now Playing card (title/artist/playback state and progress).
pub fn now_playing_card(snapshot: Option<&NowPlayingSnapshot>) -> WidgetCardContent {
    media_card(snapshot)
}

/// Media card showing the current Now Playing metadata.
pub fn media_card(snapshot: Option<&NowPlayingSnapshot>) -> WidgetCardContent {
    now_playing_content("Now Playing", snapshot)
}

/// Audio card: the same Now Playing source with a compact audio title.
pub fn audio_card(snapshot: Option<&NowPlayingSnapshot>) -> WidgetCardContent {
    now_playing_content("Audio", snapshot)
}

fn now_playing_content(title: &str, snapshot: Option<&NowPlayingSnapshot>) -> WidgetCardContent {
    let Some(snapshot) = snapshot else {
        return WidgetCardContent::new(title, "Nothing playing", "No media", "Idle", None);
    };
    let state = snapshot.playback_state();
    let track_title = snapshot
        .title()
        .map(|value| bounded_text(value, MAX_PRIMARY_BYTES))
        .unwrap_or_default();
    let artist = snapshot
        .artist()
        .map(|value| bounded_text(value, MAX_PRIMARY_BYTES))
        .unwrap_or_default();
    let album = snapshot
        .album()
        .map(|value| bounded_text(value, MAX_PRIMARY_BYTES))
        .unwrap_or_default();
    let progress = playback_progress(snapshot.elapsed_ms(), snapshot.duration_ms());
    let has_metadata = !track_title.is_empty() || !artist.is_empty() || !album.is_empty();
    if !has_metadata && state == PlaybackState::Unknown && snapshot.duration_ms().is_none() && progress.is_none() {
        return WidgetCardContent::new(title, "Nothing playing", "No media", "Idle", progress);
    }
    let primary = if !track_title.is_empty() {
        track_title.clone()
    } else if !artist.is_empty() {
        artist.clone()
    } else if !album.is_empty() {
        album.clone()
    } else {
        "Nothing playing".to_owned()
    };
    let secondary = if !track_title.is_empty() {
        if !artist.is_empty() {
            artist
        } else if !album.is_empty() {
            album
        } else {
            "Unknown artist".to_owned()
        }
    } else if !artist.is_empty() {
        if !album.is_empty() { album } else { "Unknown album".to_owned() }
    } else if !album.is_empty() {
        album
    } else {
        "No media".to_owned()
    };
    let badge = match state {
        PlaybackState::Playing => "Playing",
        PlaybackState::Paused => "Paused",
        PlaybackState::Stopped => "Stopped",
        PlaybackState::Unknown => "Unknown",
    };
    WidgetCardContent::new(title, primary, secondary, badge, progress)
}

/// Clock card from the paired phone's in-app clock.
pub fn clock_card(snapshot: Option<&DeviceTimeSnapshot>) -> WidgetCardContent {
    let Some(snapshot) = snapshot else {
        return WidgetCardContent::new("Clock", "--:--", "No phone clock", "--", None);
    };
    let Some((time, date)) = format_local_clock(snapshot) else {
        return WidgetCardContent::new("Clock", "--:--", "Clock unavailable", "--", None);
    };
    let offset = i32::from(snapshot.time_zone_offset_minutes) + i32::from(snapshot.daylight_savings_offset_minutes);
    WidgetCardContent::new("Clock", time, date, format_utc_offset(offset), None)
}

fn format_local_clock(snapshot: &DeviceTimeSnapshot) -> Option<(String, String)> {
    let utc_secs = snapshot.utc.duration_since(UNIX_EPOCH).ok()?.as_secs();
    let offset_minutes = i64::from(snapshot.time_zone_offset_minutes) + i64::from(snapshot.daylight_savings_offset_minutes);
    let utc_secs = i64::try_from(utc_secs).ok()?;
    let local_secs = utc_secs.checked_add(offset_minutes.checked_mul(60)?)?;
    if local_secs < 0 {
        return None;
    }
    let local_secs = local_secs as u64;
    let days = local_secs / 86_400;
    let seconds_of_day = local_secs % 86_400;
    let hours = seconds_of_day / 3_600;
    let minutes = (seconds_of_day % 3_600) / 60;
    let days_i64 = i64::try_from(days).ok()?;
    let (year, month, day) = civil_from_days(days_i64);
    Some((format!("{hours:02}:{minutes:02}"), format!("{year:04}-{month:02}-{day:02}")))
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era = (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 { month_prime + 3 } else { month_prime - 9 };
    if month <= 2 {
        year += 1;
    }
    (year, month as u32, day as u32)
}

fn format_utc_offset(offset_minutes: i32) -> String {
    if offset_minutes == 0 {
        return "UTC".to_owned();
    }
    let sign = if offset_minutes < 0 { '-' } else { '+' };
    let total = offset_minutes.unsigned_abs();
    let hours = total / 60;
    let minutes = total % 60;
    format!("UTC{sign}{hours:02}:{minutes:02}")
}

/// Link / connection card. No phone name or address is ever included.
pub fn link_card(connected: Option<bool>) -> WidgetCardContent {
    match connected {
        Some(true) => WidgetCardContent::new("Link", "CarPlay connected", "Phone link ready", "Online", None),
        Some(false) => WidgetCardContent::new("Link", "Phone disconnected", "CarPlay link lost", "Offline", None),
        None => WidgetCardContent::new("Link", "No link data", "CarPlay", "--", None),
    }
}

/// Route guidance card: maneuver arrow/label, road, distance/ETA and optional
/// EV arrival estimate.
pub fn route_guidance_card(snapshot: Option<&RouteGuidanceSnapshot>, ev_battery_capacity_wh: Option<u32>) -> WidgetCardContent {
    let Some(snapshot) = snapshot.filter(|snapshot| !snapshot.is_empty()) else {
        return WidgetCardContent::new("Route", "No route", "Route guidance unavailable", "Off", None);
    };
    if snapshot.route_guidance_state() == Some(RouteGuidanceState::NoRouteSetARouteIsNotSet) {
        return WidgetCardContent::new("Route", "No route", "Route guidance unavailable", "Off", None);
    }

    let state_badge = match snapshot.route_guidance_state() {
        Some(RouteGuidanceState::ReroutingRecalculatingTheRoute) => Some("↻ Rerouting"),
        Some(RouteGuidanceState::LoadingRetrievingRoutingInformation) => Some("… Loading"),
        Some(RouteGuidanceState::LocatingLocationPositionNotAvailable) => Some("… Locating"),
        Some(RouteGuidanceState::ProceedToRouteVehicleNeedsToJoinTheRoute) => Some("→ Join route"),
        Some(RouteGuidanceState::ArrivedArrivedAtTheDestination) => Some("✓ Arrived"),
        Some(RouteGuidanceState::RouteSetARouteIsSet) | Some(RouteGuidanceState::NoRouteSetARouteIsNotSet) | None => None,
    };
    let badge = if let Some(state_badge) = state_badge {
        state_badge.to_owned()
    } else if let Some(maneuver_type) = snapshot.maneuver_type() {
        let (glyph, label) = maneuver_arrow(Some(maneuver_type));
        format!("{glyph} {label}")
    } else if let Some(description) = snapshot.maneuver_description() {
        let description = bounded_text(description, MAX_BADGE_BYTES);
        if description.is_empty() { "Route".to_owned() } else { description }
    } else {
        "Route".to_owned()
    };

    let next_road = snapshot
        .after_maneuver_road_name()
        .map(|value| bounded_text(value, MAX_PRIMARY_BYTES))
        .filter(|value| !value.is_empty());
    let current_road = snapshot
        .current_road_name()
        .map(|value| bounded_text(value, MAX_PRIMARY_BYTES))
        .filter(|value| !value.is_empty());
    let maneuver_description = snapshot
        .maneuver_description()
        .map(|value| bounded_text(value, MAX_PRIMARY_BYTES))
        .filter(|value| !value.is_empty());
    let primary = next_road
        .clone()
        .or_else(|| current_road.clone())
        .or(maneuver_description)
        .unwrap_or_else(|| "Continue on route".to_owned());

    let mut parts: Vec<String> = Vec::new();
    if let Some(distance) = distance_text(
        snapshot.distance_remaining_to_next_maneuver_display_string(),
        snapshot.distance_remaining_to_next_maneuver(),
        snapshot.distance_remaining_to_next_maneuver_display_units(),
    ) {
        parts.push(distance);
    }
    if let Some(distance) = distance_text(
        snapshot.distance_remaining_display_string(),
        snapshot.distance_remaining(),
        snapshot.distance_remaining_display_units(),
    ) {
        if parts.first() != Some(&distance) {
            parts.push(distance);
        }
    }
    if let Some(remaining) = snapshot.time_remaining_to_destination() {
        parts.push(format!("ETA {}", format_remaining_time(remaining)));
    } else if let Some(eta) = snapshot.estimated_time_of_arrival() {
        parts.push(format_eta_utc(eta));
    }
    if let Some(ev) = format_ev_arrival(snapshot.arrival_battery_level(), ev_battery_capacity_wh) {
        parts.push(ev);
    }
    if let (Some(next), Some(current)) = (&next_road, &current_road)
        && next != current
    {
        parts.push(format!("via {current}"));
    }
    let secondary = join_parts(&parts, " · ", MAX_SECONDARY_BYTES);
    let secondary = if secondary.is_empty() {
        "Route guidance active".to_owned()
    } else {
        secondary
    };
    WidgetCardContent::new("Route", primary, secondary, badge, None)
}

/// Maneuver arrow glyph and short text label for a [`ManeuverType`].
pub fn maneuver_arrow(maneuver_type: Option<ManeuverType>) -> (&'static str, &'static str) {
    use ManeuverType::*;
    let Some(maneuver_type) = maneuver_type else {
        return ("↑", "Continue");
    };
    match maneuver_type {
        NoTurnDefaultValue | ContinueToFollowTheRoadTheVehicleIsCurrentlyOn => ("↑", "Continue"),
        LeftTurnAngleIsBetween45And135Degrees | AtTheEndOfTheRoadTurnLeft => ("←", "Turn left"),
        RightTurnAngleIsBetween45And135Degrees | AtTheEndOfTheRoadTurnRight => ("→", "Turn right"),
        Value3 => ("↑", "Straight"),
        MakeAUTurn | MakeAUTurnAndProceedToTheRoute | MakeAUTurnWhenPossible | UseTheRoundaboutToMakeAUTurn => ("↶", "U-turn"),
        EnterRoundabout => ("↻", "Roundabout"),
        ExitRoundabout => ("↻", "Exit roundabout"),
        Value13 => ("↖", "Keep left"),
        Value14 => ("↗", "Keep right"),
        Value24 | Value25 | ArriveAtDestinationDestinationHasBeenReachedNavigationWillEnd => ("✓", "Arrive"),
        Value10 | Value27 => ("■", "End of directions"),
        ProceedToTheBeginningOfTheRoute => ("↺", "To route"),
        OffRampTakeTheRampToLeaveTheHighway => ("↘", "Off ramp"),
        HighwayOffRampLeftExitTheHighwayOnTheLeft => ("↙", "Exit left"),
        HighwayOffRampRightExitTheHighwayOnTheRight => ("↘", "Exit right"),
        OnRampTakeTheRampToMergeOntoTheHighway => ("↗", "On ramp"),
        EnterFerry | ExitFerry | ChangeToADifferentFerry => ("→", "Ferry"),
        SharpLeftTurnAngleIsBetween135And180Degrees => ("↰", "Sharp left"),
        SharpRightTurnAngleIsBetween135And180Degrees => ("↱", "Sharp right"),
        SlightLeftTurnTurnOntoADifferentRoadCompareToKeepLeft => ("↖", "Slight left"),
        SlightRightTurnTurnOntoADifferentRoadCompareToKeepRight => ("↗", "Slight right"),
        Value51 => ("↔", "Change highway"),
        ChangeHighwayLeftHighwayToHighwayChangeFromTheLeftSideOfTheRoad => ("↖", "Highway left"),
        Value53 => ("↗", "Highway right"),
        RoundaboutExit1ExitTheRoundaboutAtThe1stStreet
        | RoundaboutExit2ExitTheRoundaboutAtThe2ndStreet
        | RoundaboutExit3ExitTheRoundaboutAtThe3rdStreet
        | RoundaboutExit4ExitTheRoundaboutAtThe4thStreet
        | RoundaboutExit5ExitTheRoundaboutAtThe5thStreet
        | RoundaboutExit6ExitTheRoundaboutAtThe6thStreet
        | RoundaboutExit7ExitTheRoundaboutAtThe7thStreet
        | RoundaboutExit8ExitTheRoundaboutAtThe8thStreet
        | RoundaboutExit9ExitTheRoundaboutAtThe9thStreet
        | RoundaboutExit10ExitTheRoundaboutAtThe10thStreet
        | RoundaboutExit11ExitTheRoundaboutAtThe11thStreet
        | RoundaboutExit12ExitTheRoundaboutAtThe12thStreet
        | RoundaboutExit13ExitTheRoundaboutAtThe13thStreet
        | RoundaboutExit14ExitTheRoundaboutAtThe14thStreet
        | RoundaboutExit15ExitTheRoundaboutAtThe15thStreet
        | RoundaboutExit16ExitTheRoundaboutAtThe16thStreet
        | RoundaboutExit17ExitTheRoundaboutAtThe17thStreet
        | RoundaboutExit18ExitTheRoundaboutAtThe18thStreet
        | RoundaboutExit19ExitTheRoundaboutAtThe19thStreet => ("↻", "Roundabout"),
    }
}

fn distance_text(display_string: Option<&str>, meters: Option<u32>, units: Option<DistanceDisplayUnits>) -> Option<String> {
    if let Some(display) = display_string {
        let display = bounded_text(display, MAX_PRIMARY_BYTES);
        if !display.is_empty() {
            return Some(display);
        }
    }
    meters.map(|meters| format_distance(meters, units))
}

/// Format a distance from meters; uses the reported display units when known.
pub fn format_distance(meters: u32, units: Option<DistanceDisplayUnits>) -> String {
    match units {
        Some(DistanceDisplayUnits::M) => {
            if meters >= 1000 {
                format_km(meters)
            } else {
                format!("{meters} m")
            }
        }
        Some(DistanceDisplayUnits::Km) => format_km(meters),
        None => {
            if meters >= 1000 {
                format_km(meters)
            } else {
                format!("{meters} m")
            }
        }
        Some(DistanceDisplayUnits::Miles) => format_miles(meters),
        Some(DistanceDisplayUnits::Yards) => {
            let yards = (u64::from(meters) * 10_936 + 5_000) / 10_000;
            if yards >= 1760 {
                format_miles(meters)
            } else {
                format!("{yards} yd")
            }
        }
        Some(DistanceDisplayUnits::Ft) => {
            let feet = (u64::from(meters) * 3_281 + 500) / 1000;
            if feet >= 5280 { format_miles(meters) } else { format!("{feet} ft") }
        }
    }
}

fn format_km(meters: u32) -> String {
    let tenths = (u64::from(meters) + 50) / 100;
    let whole = tenths / 10;
    let fraction = tenths % 10;
    if fraction == 0 {
        format!("{whole} km")
    } else {
        format!("{whole}.{fraction} km")
    }
}

fn format_miles(meters: u32) -> String {
    let tenths = (u64::from(meters) * 10 + 804) / 1609;
    let whole = tenths / 10;
    let fraction = tenths % 10;
    if fraction == 0 {
        format!("{whole} mi")
    } else {
        format!("{whole}.{fraction} mi")
    }
}

fn format_remaining_time(seconds: u64) -> String {
    let minutes = if seconds == 0 { 0 } else { (seconds - 1) / 60 + 1 };
    if minutes >= 60 {
        format!("{} h {:02} min", minutes / 60, minutes % 60)
    } else {
        format!("{minutes} min")
    }
}

fn format_eta_utc(timestamp: u64) -> String {
    let seconds_of_day = timestamp % 86_400;
    let hours = seconds_of_day / 3_600;
    let minutes = (seconds_of_day % 3_600) / 60;
    format!("ETA {hours:02}:{minutes:02} UTC")
}

/// Format an EV arrival estimate. A known capacity yields a percentage; a
/// small raw value (0..=100) is treated as an already-percent value; otherwise
/// the watt-hour value is shown as kWh rather than inventing a percentage.
pub fn format_ev_arrival(arrival_battery_level: Option<u32>, capacity_wh: Option<u32>) -> Option<String> {
    let level = arrival_battery_level?;
    if let Some(capacity) = capacity_wh.filter(|capacity| *capacity > 0) {
        let percent = (u64::from(level).saturating_mul(100) / u64::from(capacity)).min(100);
        return Some(format!("EV {percent}%"));
    }
    if level <= 100 {
        return Some(format!("EV {level}%"));
    }
    let tenths_kwh = (u64::from(level).saturating_mul(10) + 500) / 1000;
    Some(format!("EV {}.{} kWh", tenths_kwh / 10, tenths_kwh % 10))
}

fn join_parts(parts: &[String], separator: &str, max_bytes: usize) -> String {
    let mut out = String::new();
    for part in parts {
        let part = bounded_text(part, max_bytes);
        if part.is_empty() {
            continue;
        }
        let extra = if out.is_empty() { 0 } else { separator.len() };
        if out.len() + extra + part.len() > max_bytes {
            if out.is_empty() {
                out.push_str(&bounded_text(&part, max_bytes));
            }
            break;
        }
        if !out.is_empty() {
            out.push_str(separator);
        }
        out.push_str(&part);
    }
    out
}

/// Call status card. The display label is sanitized, capped and phone-like
/// digit runs are masked; `Debug` never prints the label.
pub fn call_card(snapshot: Option<&CallStateSnapshot>, now_unix_secs: Option<u64>) -> WidgetCardContent {
    let Some(snapshot) = snapshot else {
        return WidgetCardContent::new("Call", "No call", "Idle", "Idle", None);
    };
    let status = snapshot.status();
    if status == CallStatus::Idle {
        return WidgetCardContent::new("Call", "No call", "Idle", "Idle", None);
    }
    let direction = match snapshot.direction() {
        CallDirection::Incoming => "Incoming",
        CallDirection::Outgoing => "Outgoing",
        CallDirection::Unknown => "Call",
    };
    let badge = match status {
        CallStatus::Idle => "Idle",
        CallStatus::Sending => "Sending",
        CallStatus::Ringing => "Ringing",
        CallStatus::Active if snapshot.is_conferenced() => "Conference",
        CallStatus::Active => "Active",
        CallStatus::Held => "Held",
        CallStatus::Disconnected => match snapshot.disconnect_reason() {
            Some(catplay_carplay::call_state::DisconnectReason::Ended) => "Ended",
            Some(catplay_carplay::call_state::DisconnectReason::Declined) => "Declined",
            Some(catplay_carplay::call_state::DisconnectReason::Failed) => "Failed",
            None => "Ended",
        },
    };
    if status == CallStatus::Disconnected {
        let secondary = match snapshot.disconnect_reason() {
            Some(catplay_carplay::call_state::DisconnectReason::Declined) => "Call declined",
            Some(catplay_carplay::call_state::DisconnectReason::Failed) => "Call failed",
            Some(catplay_carplay::call_state::DisconnectReason::Ended) | None => "Call ended",
        };
        return WidgetCardContent::new("Call", "Call ended", secondary, badge, None);
    }

    let label = snapshot.display_name().and_then(sanitize_call_label);
    let fallback = match snapshot.direction() {
        CallDirection::Incoming => "Incoming call",
        CallDirection::Outgoing => "Outgoing call",
        CallDirection::Unknown => "Phone call",
    };
    let primary = label.unwrap_or_else(|| fallback.to_owned());
    let duration = if matches!(status, CallStatus::Active | CallStatus::Held) {
        snapshot
            .start_timestamp()
            .and_then(|start| now_unix_secs.and_then(|now| now.checked_sub(start)))
            .map(format_duration)
    } else {
        None
    };
    let mut parts: Vec<String> = Vec::new();
    if snapshot.direction() != CallDirection::Unknown {
        parts.push(direction.to_owned());
    }
    if snapshot.is_conferenced() {
        parts.push("Conference".to_owned());
    }
    let status_text = match status {
        CallStatus::Sending => "Sending",
        CallStatus::Ringing => "Ringing",
        CallStatus::Active => "Active",
        CallStatus::Held => "On hold",
        CallStatus::Idle | CallStatus::Disconnected => "",
    };
    if !status_text.is_empty() {
        parts.push(status_text.to_owned());
    }
    if let Some(duration) = duration {
        parts.push(duration);
    }
    let secondary = join_parts(&parts, " · ", MAX_SECONDARY_BYTES);
    WidgetCardContent::new("Call", primary, secondary, badge, None)
}

/// Format a call duration as `MM:SS` or `H:MM:SS`.
pub fn format_duration(total_seconds: u64) -> String {
    let hours = total_seconds / 3_600;
    let minutes = (total_seconds % 3_600) / 60;
    let seconds = total_seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

fn sanitize_call_label(raw: &str) -> Option<String> {
    let sanitized = bounded_text(raw, MAX_PRIMARY_BYTES);
    if sanitized.is_empty() {
        return None;
    }
    let digits = sanitized.chars().filter(|c| c.is_numeric()).count();
    if digits >= 4 {
        let keep_from = digits.saturating_sub(2);
        let mut seen = 0usize;
        let mut masked = String::with_capacity(sanitized.len());
        for c in sanitized.chars() {
            if c.is_numeric() {
                if seen < keep_from {
                    masked.push('*');
                } else {
                    masked.push(c);
                }
                seen += 1;
            } else {
                masked.push(c);
            }
        }
        masked = bounded_text(&masked, MAX_PRIMARY_BYTES);
        return (!masked.is_empty()).then_some(masked);
    }
    Some(sanitized)
}

/// Phone power status card: battery percentage, charging state and progress.
pub fn power_card(snapshot: Option<&PowerStatusSnapshot>) -> WidgetCardContent {
    let Some(snapshot) = snapshot.filter(|snapshot| !snapshot.is_empty()) else {
        return WidgetCardContent::new("Power", "Battery unavailable", "No phone power data", "--", None);
    };
    let battery = snapshot.battery_percent().map(|value| value.min(100));
    let primary = battery
        .map(|value| format!("{value}%"))
        .unwrap_or_else(|| "Battery —".to_owned());
    let badge = match snapshot.charging_state() {
        Some(ChargingState::Charging) => "Charging",
        Some(ChargingState::Charged) => "Charged",
        Some(ChargingState::Disabled) => "Not charging",
        None => match snapshot.external_charger_connected() {
            Some(true) => "External power",
            Some(false) => "On battery",
            None => "Battery",
        },
    };
    let mut parts: Vec<String> = Vec::new();
    match snapshot.external_charger_connected() {
        Some(true) => parts.push("External power".to_owned()),
        Some(false) => parts.push("On battery".to_owned()),
        None => {}
    }
    if let Some(voltage_mv) = snapshot.charger_voltage() {
        parts.push(format!("{:.1} V", f32::from(voltage_mv) / 1000.0));
    }
    if let Some(current_ma) = snapshot.charger_current() {
        parts.push(format!("{:.1} A", f32::from(current_ma) / 1000.0));
    }
    if parts.is_empty() {
        match snapshot.charging_state() {
            Some(ChargingState::Charging) => parts.push("Phone charging".to_owned()),
            Some(ChargingState::Charged) => parts.push("Fully charged".to_owned()),
            Some(ChargingState::Disabled) => parts.push("Not charging".to_owned()),
            None => parts.push("Phone power".to_owned()),
        }
    }
    let secondary = join_parts(&parts, " · ", MAX_SECONDARY_BYTES);
    let progress = battery.map(|value| value as f32 / 100.0);
    WidgetCardContent::new("Power", primary, secondary, badge, progress)
}

/// Communications / network card: sanitized carrier, signal bars and
/// registration status.
pub fn comms_card(snapshot: Option<&CommsStatusSnapshot>) -> WidgetCardContent {
    let Some(snapshot) = snapshot.filter(|snapshot| !snapshot.is_empty()) else {
        return WidgetCardContent::new("Network", "No carrier", "No phone network data", "--", None);
    };
    let carrier = snapshot
        .carrier_name()
        .map(|name| bounded_text(name, MAX_PRIMARY_BYTES))
        .filter(|name| !name.is_empty());
    let primary = carrier.unwrap_or_else(|| "Carrier unavailable".to_owned());
    let bars = snapshot
        .signal_strength()
        .map(|value| value.min(MAX_SIGNAL_BARS));
    let badge = if snapshot.airplane_mode() == Some(true) {
        "Airplane".to_owned()
    } else if let Some(bars) = bars {
        format!("Signal {bars}/{MAX_SIGNAL_BARS}")
    } else {
        "--".to_owned()
    };
    let mut parts: Vec<String> = Vec::new();
    if snapshot.airplane_mode() == Some(true) {
        parts.push("Airplane mode".to_owned());
    }
    let registration = match snapshot.registration_status() {
        Some(RegistrationStatus::RegisteredHome) => "Home network",
        Some(RegistrationStatus::RegisteredRoaming) => "Roaming",
        Some(RegistrationStatus::Searching) => "Searching",
        Some(RegistrationStatus::NotRegistered) => "Not registered",
        Some(RegistrationStatus::Denied) => "Denied",
        Some(RegistrationStatus::EmergencyCallsOnly) => "Emergency only",
        Some(RegistrationStatus::Unknown) | None => "Status unknown",
    };
    parts.push(registration.to_owned());
    if snapshot.mute_status() == Some(true) {
        parts.push("Muted".to_owned());
    }
    if let Some(count) = snapshot.current_call_count().filter(|count| *count > 0) {
        parts.push(if count == 1 {
            "1 call".to_owned()
        } else {
            format!("{count} calls")
        });
    }
    if let Some(count) = snapshot.new_voicemail_count().filter(|count| *count > 0) {
        parts.push(format!("{count} voicemail"));
    }
    let secondary = join_parts(&parts, " · ", MAX_SECONDARY_BYTES);
    let progress = bars.map(|bars| bars as f32 / f32::from(MAX_SIGNAL_BARS));
    WidgetCardContent::new("Network", primary, secondary, badge, progress)
}

/// Vehicle card, reusing the bounded one-line [`format_vehicle_widget`].
pub fn vehicle_card(snapshot: Option<&VehicleData>) -> WidgetCardContent {
    let Some(snapshot) = snapshot else {
        return WidgetCardContent::new(
            "Vehicle",
            format_vehicle_widget(&VehicleData::default()),
            "No vehicle data",
            "Unavailable",
            None,
        );
    };
    if snapshot.is_empty() {
        return WidgetCardContent::new("Vehicle", format_vehicle_widget(snapshot), "No vehicle data", "Unavailable", None);
    }
    let source = match snapshot.source() {
        VehicleDataSource::Car => "Car data",
        VehicleDataSource::Emulated => "Emulated data",
        VehicleDataSource::Unknown => "Vehicle data",
    };
    let badge = match snapshot.parked() {
        Some(true) => "Parked".to_owned(),
        Some(false) => "Driving".to_owned(),
        None => match snapshot.source() {
            VehicleDataSource::Car => "Car".to_owned(),
            VehicleDataSource::Emulated => "Emulated".to_owned(),
            VehicleDataSource::Unknown => "Vehicle".to_owned(),
        },
    };
    let gear = match snapshot.gear() {
        Some(Gear::Park) => Some("Park"),
        Some(Gear::Reverse) => Some("Reverse"),
        Some(Gear::Neutral) => Some("Neutral"),
        Some(Gear::Drive) => Some("Drive"),
        Some(Gear::Sport) => Some("Sport"),
        Some(Gear::Low) => Some("Low"),
        Some(Gear::Unknown) | None => None,
    };
    let secondary = match gear {
        Some(gear) => format!("{source} · {gear}"),
        None => source.to_owned(),
    };
    let summary = format_vehicle_widget(snapshot);
    let progress = snapshot
        .ev_battery_pct()
        .map(|value| value.min(100) as f32 / 100.0);
    WidgetCardContent::new("Vehicle", summary, secondary, badge, progress)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use catplay_carplay::call_state::CallStateStore;
    use catplay_carplay::comms_status::CommsStatusStore;
    use catplay_carplay::now_playing::NowPlayingStore;
    use catplay_carplay::power_status::PowerStatusStore;
    use catplay_carplay::route_guidance::RouteGuidanceStore;
    use catplay_carplay::vehicle_status::{VehicleDataStore, VehicleDataUpdate};
    use catplay_csm::decoder::CsmPacked;
    use catplay_csm::msg::{
        BatteryChargingState, CallStateUpdate, CallStateUpdateDirection, CallStateUpdateStatus, CommunicationsUpdate,
        CommunicationsUpdateRegistrationStatus, CommunicationsUpdateSignalStrength, ManeuverType, NowPlayingUpdate,
        NowPlayingUpdateMediaItemAttributes, NowPlayingUpdatePlaybackAttributes, PlaybackStatus, PowerUpdate,
        RouteGuidanceManeuverInformation, RouteGuidanceState, RouteGuidanceUpdate,
    };
    use catplay_raster::split_screen::SplitMode;

    use super::*;

    fn populated_now_playing() -> NowPlayingSnapshot {
        let store = NowPlayingStore::new();
        store.apply(&NowPlayingUpdate {
            media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
                media_item_title: Some("Test Song".into()),
                media_item_artist: Some("Test Artist".into()),
                media_item_album_title: Some("Test Album".into()),
                media_item_playback_duration_in_milliseconds: Some(200_000),
                ..Default::default()
            }),
            playback_attributes: Some(NowPlayingUpdatePlaybackAttributes {
                playback_status: Some(PlaybackStatus::Playing),
                playback_elapsed_time_in_milliseconds: Some(50_000),
                ..Default::default()
            }),
        });
        store.reader().snapshot()
    }

    fn populated_route() -> RouteGuidanceSnapshot {
        let store = RouteGuidanceStore::new();
        store.apply(&RouteGuidanceUpdate {
            route_guidance_state: Some(RouteGuidanceState::RouteSetARouteIsSet),
            current_road_name: Some("Synthetic Current Road".into()),
            destination_name: Some("Synthetic Secret Destination".into()),
            estimated_time_of_arrival: Some(1_767_225_600),
            time_remaining_to_destination: Some(1_800),
            distance_remaining: Some(12_345),
            distance_remaining_display_string: Some("12 km".into()),
            distance_remaining_display_units: Some(DistanceDisplayUnits::Km),
            distance_remaining_to_next_maneuver: Some(450),
            distance_remaining_to_next_maneuver_display_string: Some("450 m".into()),
            distance_remaining_to_next_maneuver_display_units: Some(DistanceDisplayUnits::M),
            route_guidance_maneuver_current_list: Some(CsmPacked::from(vec![1u16])),
            arrival_battery_level: Some(62_000),
            ..Default::default()
        });
        store.apply_maneuver(&RouteGuidanceManeuverInformation {
            route_guidance_display_component_id: 1,
            index: 1,
            maneuver_description: Some("Turn right".into()),
            maneuver_type: Some(ManeuverType::RightTurnAngleIsBetween45And135Degrees),
            after_maneuver_road_name: Some("Synthetic Next Road".into()),
            ..Default::default()
        });
        store.reader().snapshot()
    }

    fn populated_call() -> CallStateSnapshot {
        let store = CallStateStore::new();
        let _ = store.apply(&CallStateUpdate {
            call_uuid: Some("synthetic-call".into()),
            status: CallStateUpdateStatus::Active,
            direction: Some(CallStateUpdateDirection::Incoming),
            display_name: Some("Synthetic Caller".into()),
            start_timestamp: Some(1_700_000_000),
            ..Default::default()
        });
        store.reader().snapshot()
    }

    fn populated_power() -> PowerStatusSnapshot {
        let store = PowerStatusStore::new();
        store.apply(&PowerUpdate {
            battery_charge_level: Some(87),
            battery_charging_state: Some(BatteryChargingState::Charging),
            is_external_charger_connected: Some(true),
            charger_voltage: Some(5_000),
            charger_current: Some(1_200),
            ..Default::default()
        });
        store.reader().snapshot()
    }

    fn populated_comms() -> CommsStatusSnapshot {
        let store = CommsStatusStore::new();
        store.apply(&CommunicationsUpdate {
            signal_strength: Some(CommunicationsUpdateSignalStrength::Value4Bars),
            registration_status: Some(CommunicationsUpdateRegistrationStatus::RegisteredHome),
            airplane_mode_status: Some(false),
            carrier_name: Some("Test Carrier".into()),
            ..Default::default()
        });
        store.reader().snapshot()
    }

    fn populated_vehicle() -> VehicleData {
        let store = VehicleDataStore::new();
        store.apply_car(&VehicleDataUpdate {
            parked: Some(false),
            gear: Some(Gear::Drive),
            speed_kph: Some(64.0),
            range_km: Some(310),
            ev_battery_pct: Some(66),
            fuel_pct: Some(40),
            outside_temp_c: Some(12.0),
        });
        store.reader().snapshot()
    }

    fn populated_device_time() -> DeviceTimeSnapshot {
        DeviceTimeSnapshot {
            utc: UNIX_EPOCH + Duration::from_secs(1_767_225_600),
            time_zone_offset_minutes: 60,
            daylight_savings_offset_minutes: 0,
        }
    }

    fn populated_context() -> WidgetCardContext {
        WidgetCardContext::new()
            .with_now_playing(populated_now_playing())
            .with_route(populated_route())
            .with_call(populated_call())
            .with_power(populated_power())
            .with_comms(populated_comms())
            .with_vehicle(populated_vehicle())
            .with_device_time(populated_device_time())
            .with_link_connected(true)
            .with_now_unix_secs(1_700_000_010)
            .with_ev_battery_capacity_wh(100_000)
    }

    fn assert_bounded(content: &WidgetCardContent) {
        assert!(content.title.len() <= MAX_TITLE_BYTES);
        assert!(content.primary.len() <= MAX_PRIMARY_BYTES);
        assert!(content.secondary.len() <= MAX_SECONDARY_BYTES);
        assert!(content.badge.len() <= MAX_BADGE_BYTES);
        if let Some(progress) = content.progress {
            assert!(progress.is_finite());
            assert!((0.0..=1.0).contains(&progress));
        }
        assert!(content.title.is_char_boundary(content.title.len()));
        assert!(content.primary.is_char_boundary(content.primary.len()));
        assert!(content.secondary.is_char_boundary(content.secondary.len()));
        assert!(content.badge.is_char_boundary(content.badge.len()));
    }

    #[test]
    fn widget_cards_cover_every_kind_with_populated_data() {
        let ctx = populated_context();
        let cards: Vec<_> = WidgetKind::ALL
            .into_iter()
            .map(|kind| (kind, format_widget_card(kind, &ctx)))
            .collect();
        assert_eq!(cards.len(), WidgetKind::ALL.len());
        for (kind, card) in &cards {
            assert_bounded(card);
            assert!(!card.title.is_empty(), "{kind:?}");
            assert!(!card.primary.is_empty(), "{kind:?}");
            assert!(!card.secondary.is_empty(), "{kind:?}");
            assert!(!card.badge.is_empty(), "{kind:?}");
        }

        let media = format_widget_card(WidgetKind::Media, &ctx);
        assert_eq!(media.title, "Now Playing");
        assert_eq!(media.primary, "Test Song");
        assert_eq!(media.secondary, "Test Artist");
        assert_eq!(media.badge, "Playing");
        assert_eq!(media.progress, Some(0.25));

        let audio = format_widget_card(WidgetKind::Audio, &ctx);
        assert_eq!(audio.title, "Audio");
        assert_eq!(audio.primary, "Test Song");
        assert_eq!(audio.progress, Some(0.25));

        let route = format_widget_card(WidgetKind::Route, &ctx);
        assert_eq!(route.title, "Route");
        assert_eq!(route.primary, "Synthetic Next Road");
        assert!(route.secondary.contains("450 m"), "{}", route.secondary);
        assert!(route.secondary.contains("12 km"), "{}", route.secondary);
        assert!(route.secondary.contains("ETA 30 min"), "{}", route.secondary);
        assert!(route.secondary.contains("EV 62%"), "{}", route.secondary);
        assert!(route.secondary.contains("via Synthetic Current Road"), "{}", route.secondary);
        assert!(route.badge.contains('→'), "{}", route.badge);
        assert!(route.badge.contains("Turn right"), "{}", route.badge);

        let call = format_widget_card(WidgetKind::Call, &ctx);
        assert_eq!(call.title, "Call");
        assert_eq!(call.primary, "Synthetic Caller");
        assert_eq!(call.badge, "Active");
        assert!(call.secondary.contains("Incoming"), "{}", call.secondary);
        assert!(call.secondary.contains("00:10"), "{}", call.secondary);

        let power = format_widget_card(WidgetKind::Battery, &ctx);
        assert_eq!(power.title, "Power");
        assert_eq!(power.primary, "87%");
        assert_eq!(power.badge, "Charging");
        assert!(power.secondary.contains("External power"), "{}", power.secondary);
        assert!(power.secondary.contains("5.0 V"), "{}", power.secondary);
        assert_eq!(power.progress, Some(0.87));

        let network = format_widget_card(WidgetKind::Network, &ctx);
        assert_eq!(network.title, "Network");
        assert_eq!(network.primary, "Test Carrier");
        assert_eq!(network.badge, "Signal 4/5");
        assert!(network.secondary.contains("Home network"), "{}", network.secondary);
        assert_eq!(network.progress, Some(0.8));

        let vehicle = format_widget_card(WidgetKind::Vehicle, &ctx);
        assert_eq!(vehicle.title, "Vehicle");
        assert_eq!(vehicle.primary, format_vehicle_widget(&populated_vehicle()));
        assert!(vehicle.primary.contains("Driving"));
        assert_eq!(vehicle.badge, "Driving");
        assert_eq!(vehicle.progress, Some(0.66));

        let clock = format_widget_card(WidgetKind::Clock, &ctx);
        assert_eq!(clock.title, "Clock");
        assert_eq!(clock.primary, "01:00");
        assert_eq!(clock.secondary, "2026-01-01");
        assert_eq!(clock.badge, "UTC+01:00");

        let link = format_widget_card(WidgetKind::Link, &ctx);
        assert_eq!(link.title, "Link");
        assert_eq!(link.primary, "CarPlay connected");
        assert_eq!(link.badge, "Online");
    }

    #[test]
    fn widget_cards_handle_empty_and_none_snapshots() {
        let empty = WidgetCardContext::default();
        for kind in WidgetKind::ALL {
            let card = format_widget_card(kind, &empty);
            assert_bounded(&card);
            assert!(!card.title.is_empty(), "{kind:?}");
            assert!(!card.primary.is_empty(), "{kind:?}");
            assert!(!card.secondary.is_empty(), "{kind:?}");
            assert!(!card.badge.is_empty(), "{kind:?}");
            assert_eq!(card.progress, None, "{kind:?}");
        }
        assert_eq!(clock_card(None).primary, "--:--");
        assert_eq!(link_card(None).badge, "--");
        assert_eq!(now_playing_card(None).badge, "Idle");
        assert_eq!(route_guidance_card(None, None).badge, "Off");
        assert_eq!(call_card(None, None).badge, "Idle");
        assert_eq!(power_card(None).badge, "--");
        assert_eq!(comms_card(None).badge, "--");
        assert_eq!(vehicle_card(None).badge, "Unavailable");
        assert_eq!(vehicle_card(Some(&VehicleData::default())).badge, "Unavailable");

        // Empty store snapshots stay fallback cards too.
        let store_route = RouteGuidanceStore::new();
        let route = store_route.reader().snapshot();
        assert_eq!(route_guidance_card(Some(&route), None).badge, "Off");
        let store_power = PowerStatusStore::new();
        let power = store_power.reader().snapshot();
        assert_eq!(power_card(Some(&power)).primary, "Battery unavailable");
        let store_comms = CommsStatusStore::new();
        let comms = store_comms.reader().snapshot();
        assert_eq!(comms_card(Some(&comms)).primary, "No carrier");
        let store_call = CallStateStore::new();
        let call = store_call.reader().snapshot();
        assert_eq!(call_card(Some(&call), None).primary, "No call");
    }

    #[test]
    fn widget_cards_truncate_utf8_on_character_boundaries() {
        for c in ['a', 'é', '€', '🎵'] {
            let raw = c.to_string().repeat(200);
            let text = bounded_text(&raw, MAX_PRIMARY_BYTES);
            assert!(text.len() <= MAX_PRIMARY_BYTES);
            assert_eq!(text.len() % c.len_utf8(), 0, "{c:?} split a code point");
            assert!(text.chars().all(|x| x == c));
            let card = WidgetCardContent::new(raw.clone(), raw.clone(), raw.clone(), raw, Some(0.5));
            assert_bounded(&card);
            assert_eq!(card.primary.len() % c.len_utf8(), 0);
            assert_eq!(card.secondary.len() % c.len_utf8(), 0);
            assert_eq!(card.badge.len() % c.len_utf8(), 0);
        }

        let raw = format!("{}\u{202E}\u{200B}\n\t{}", "a".repeat(MAX_PRIMARY_BYTES), "b".repeat(100));
        let text = bounded_text(&raw, MAX_PRIMARY_BYTES);
        assert_eq!(text, "a".repeat(MAX_PRIMARY_BYTES));
        assert_eq!(bounded_text(" \u{FEFF}\u{202E}\n\t ", 64), "");
    }

    #[test]
    fn widget_cards_clamp_progress_ratios() {
        assert_eq!(clamp_progress(Some(-0.5)), Some(0.0));
        assert_eq!(clamp_progress(Some(0.0)), Some(0.0));
        assert_eq!(clamp_progress(Some(1.5)), Some(1.0));
        assert_eq!(clamp_progress(Some(f32::NAN)), None);
        assert_eq!(clamp_progress(Some(f32::INFINITY)), None);
        assert_eq!(clamp_progress(None), None);
        assert_eq!(WidgetCardContent::new("t", "p", "s", "b", Some(2.0)).progress, Some(1.0));
        assert_eq!(playback_progress(Some(500), Some(100)), Some(1.0));
        assert_eq!(playback_progress(Some(50), Some(100)), Some(0.5));
        assert_eq!(playback_progress(Some(50), Some(0)), None);
        assert_eq!(playback_progress(None, Some(100)), None);
        assert_eq!(playback_progress(Some(50), None), None);
    }

    #[test]
    fn widget_cards_keep_call_and_route_private_and_mask_phone_labels() {
        let store = CallStateStore::new();
        let _ = store.apply(&CallStateUpdate {
            call_uuid: Some("secret-call".into()),
            status: CallStateUpdateStatus::Active,
            direction: Some(CallStateUpdateDirection::Incoming),
            display_name: Some("+1 (555) 010-0100\nSecret".into()),
            start_timestamp: Some(1_700_000_000),
            ..Default::default()
        });
        let snapshot = store.reader().snapshot();
        let card = call_card(Some(&snapshot), Some(1_700_000_042));
        assert_bounded(&card);
        assert!(card.primary.contains('*'), "{}", card.primary);
        assert!(card.primary.ends_with("**00 Secret"), "{}", card.primary);
        assert!(!card.primary.contains('\n'));
        for private in ["555", "0100"] {
            assert!(!card.primary.contains(private), "{}", card.primary);
        }
        let debug = format!("{card:?}");
        assert!(debug.contains("<redacted>"), "{debug}");
        for private in ["555", "0100", "Secret", "secret-call"] {
            assert!(!debug.contains(private), "{debug}");
        }

        let route = route_guidance_card(Some(&populated_route()), Some(100_000));
        assert!(!route.primary.contains("Secret Destination"));
        assert!(!route.secondary.contains("Secret Destination"));
        let debug = format!("{route:?}");
        assert!(!debug.contains("Synthetic Next Road"), "{debug}");
        assert!(!debug.contains("Secret Destination"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");

        // Carrier text is bounded and redacted in Debug too.
        let store = CommsStatusStore::new();
        store.apply(&CommunicationsUpdate {
            signal_strength: Some(CommunicationsUpdateSignalStrength::Value3Bars),
            carrier_name: Some("Private Carrier\u{202E}\nName".into()),
            ..Default::default()
        });
        let comms = comms_card(Some(&store.reader().snapshot()));
        assert_bounded(&comms);
        assert!(comms.primary.starts_with("Private Carrier"), "{}", comms.primary);
        assert!(!comms.primary.contains('\u{202E}'));
        assert!(!format!("{comms:?}").contains("Private Carrier"));
    }

    #[test]
    fn widget_cards_mask_unicode_numeric_call_labels_and_short_labels() {
        assert_eq!(sanitize_call_label("０１２３４５６７８").as_deref(), Some("*******７８"));
        assert_eq!(sanitize_call_label("٠١٢٣٤٥").as_deref(), Some("****٤٥"));
        assert_eq!(sanitize_call_label("+1 (555) 010-0100").as_deref(), Some("+* (***) ***-**00"));
        assert_eq!(sanitize_call_label("１２３-４５６").as_deref(), Some("***-*５６"));
        assert_eq!(sanitize_call_label("📞 １２３４").as_deref(), Some("📞 **３４"));

        for short in ["1", "12", "123", "１２３", "٠١٢"] {
            assert_eq!(sanitize_call_label(short).as_deref(), Some(short));
        }

        let long = "１".repeat(100);
        let masked = sanitize_call_label(&long).unwrap();
        assert!(masked.len() <= MAX_PRIMARY_BYTES);
        assert_eq!(masked.chars().count(), 21);
        assert!(masked.starts_with(&"*".repeat(19)), "{masked}");
        assert!(masked.ends_with("１１"), "{masked}");

        // The card path uses the same Unicode masking and keeps Debug redacted.
        let store = CallStateStore::new();
        let _ = store.apply(&CallStateUpdate {
            call_uuid: Some("unicode-call".into()),
            status: CallStateUpdateStatus::Active,
            direction: Some(CallStateUpdateDirection::Incoming),
            display_name: Some("٠١٢٣٤٥".into()),
            start_timestamp: Some(1_700_000_000),
            ..Default::default()
        });
        let card = call_card(Some(&store.reader().snapshot()), Some(1_700_000_001));
        assert_eq!(card.primary, "****٤٥");
        assert_eq!(card.secondary, "Incoming · Active · 00:01");
        let debug = format!("{card:?}");
        assert!(debug.contains("<redacted>"), "{debug}");
        assert!(!debug.contains('٠'), "{debug}");
        assert!(!debug.contains('٤'), "{debug}");
    }

    #[test]
    fn widget_cards_redact_title_and_pluralize_calls() {
        let card = WidgetCardContent::new("Private Title", "primary", "secondary", "badge", None);
        let debug = format!("{card:?}");
        assert!(debug.contains("<redacted>"), "{debug}");
        assert!(!debug.contains("Private Title"), "{debug}");

        let store = CommsStatusStore::new();
        store.apply(&CommunicationsUpdate {
            signal_strength: Some(CommunicationsUpdateSignalStrength::Value3Bars),
            carrier_name: Some("Test Carrier".into()),
            current_call_count: Some(1),
            ..Default::default()
        });
        let one = comms_card(Some(&store.reader().snapshot()));
        assert!(one.secondary.contains("1 call"), "{}", one.secondary);
        assert!(!one.secondary.contains("1 calls"), "{}", one.secondary);

        store.apply(&CommunicationsUpdate {
            current_call_count: Some(2),
            ..Default::default()
        });
        let two = comms_card(Some(&store.reader().snapshot()));
        assert!(two.secondary.contains("2 calls"), "{}", two.secondary);
    }

    #[test]
    fn widget_cards_format_route_states_distance_and_ev_variants() {
        let store = RouteGuidanceStore::new();
        store.apply(&RouteGuidanceUpdate {
            route_guidance_state: Some(RouteGuidanceState::ReroutingRecalculatingTheRoute),
            current_road_name: Some("Reroute Road".into()),
            distance_remaining: Some(1_500),
            distance_remaining_display_units: Some(DistanceDisplayUnits::Km),
            ..Default::default()
        });
        let rerouting = route_guidance_card(Some(&store.reader().snapshot()), None);
        assert_eq!(rerouting.primary, "Reroute Road");
        assert_eq!(rerouting.badge, "↻ Rerouting");
        assert!(rerouting.secondary.contains("1.5 km"), "{}", rerouting.secondary);

        store.apply(&RouteGuidanceUpdate {
            route_guidance_state: Some(RouteGuidanceState::RouteSetARouteIsSet),
            estimated_time_of_arrival: Some(3_600),
            time_remaining_to_destination: None,
            distance_remaining: None,
            ..Default::default()
        });
        let eta = route_guidance_card(Some(&store.reader().snapshot()), None);
        assert!(eta.secondary.contains("ETA 01:00 UTC"), "{}", eta.secondary);
        assert_eq!(format_ev_arrival(Some(62_000), Some(100_000)).as_deref(), Some("EV 62%"));
        assert_eq!(format_ev_arrival(Some(62), None).as_deref(), Some("EV 62%"));
        assert_eq!(format_ev_arrival(Some(62_000), None).as_deref(), Some("EV 62.0 kWh"));
        assert_eq!(format_ev_arrival(None, Some(100_000)), None);
        assert_eq!(format_ev_arrival(Some(200_000), Some(100_000)).as_deref(), Some("EV 100%"));
        assert_eq!(format_distance(450, Some(DistanceDisplayUnits::M)), "450 m");
        assert_eq!(format_distance(1_234, Some(DistanceDisplayUnits::Km)), "1.2 km");
        assert_eq!(format_distance(1_609, Some(DistanceDisplayUnits::Miles)), "1 mi");
        assert_eq!(format_duration(3_661), "1:01:01");
        assert_eq!(format_duration(61), "01:01");
        assert_eq!(
            maneuver_arrow(Some(ManeuverType::LeftTurnAngleIsBetween45And135Degrees)),
            ("←", "Turn left")
        );
        assert_eq!(maneuver_arrow(Some(ManeuverType::MakeAUTurn)), ("↶", "U-turn"));
        assert_eq!(maneuver_arrow(None), ("↑", "Continue"));
    }

    #[test]
    fn widget_cards_render_every_pager_page_without_panicking() {
        let ctx = populated_context();
        let empty = WidgetCardContext::default();
        let cases = [
            (
                SplitMode::Side,
                SplitRect {
                    x: 600,
                    y: 0,
                    width: 200,
                    height: 480,
                },
            ),
            (
                SplitMode::Left,
                SplitRect {
                    x: 0,
                    y: 0,
                    width: 200,
                    height: 480,
                },
            ),
            (
                SplitMode::Bottom,
                SplitRect {
                    x: 0,
                    y: 360,
                    width: 800,
                    height: 120,
                },
            ),
            (
                SplitMode::Off,
                SplitRect {
                    x: 0,
                    y: 0,
                    width: 800,
                    height: 480,
                },
            ),
            (
                SplitMode::Side,
                SplitRect {
                    x: 600,
                    y: 0,
                    width: 96,
                    height: 160,
                },
            ),
            (
                SplitMode::Bottom,
                SplitRect {
                    x: 0,
                    y: 360,
                    width: 240,
                    height: 64,
                },
            ),
        ];
        for (mode, strip) in cases {
            for widgets in [&[][..], &[WidgetKind::Clock][..], &WidgetKind::ALL[..]] {
                let mut pager = WidgetStripPager::new(mode, strip, widgets);
                for (label, context) in [("populated", &ctx), ("empty", &empty)] {
                    let pages = pager.page_count().max(1);
                    let start_page = pager.page();
                    for _ in 0..pages {
                        let page = format_pager_page(&pager, context);
                        assert_eq!(page.page, pager.page());
                        assert_eq!(page.page_count, pager.page_count());
                        assert!(page.cards.len() <= MAX_CARDS_PER_PAGE);
                        assert_eq!(page.cards.len(), pager.card_rects().len(), "{mode:?} {label}");
                        for (card, rect) in page.cards.iter().zip(pager.card_rects()) {
                            assert_eq!(card.kind, rect.kind);
                            assert_eq!(card.rect, rect.rect);
                            assert_bounded(&card.content);
                            assert!(!card.content.primary.is_empty(), "{mode:?} {label} {:?}", card.kind);
                        }
                        if pager.page_count() <= 1 {
                            assert_eq!(pager.next_page(), pager.page());
                            break;
                        }
                        pager.next_page();
                    }
                    if pager.page_count() > 0 {
                        pager.set_page(start_page.min(pager.page_count() - 1));
                    }
                }
            }
        }
        let all = format_widget_cards(&WidgetKind::ALL, &ctx);
        assert_eq!(all.len(), WidgetKind::ALL.len());
        for card in &all {
            assert_bounded(card);
        }
    }
}
