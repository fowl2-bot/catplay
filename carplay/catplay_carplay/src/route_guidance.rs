//! Bounded, privacy-safe route guidance state from iAP2 `RouteGuidanceUpdate` (0x5201)
//! and `RouteGuidanceManeuverInformation` (0x5202).
//!
//! One [`RouteGuidanceStore`] is owned by whoever reads the phone's iAP2 session and
//! hands out cloneable [`RouteGuidanceReader`]s for the UI and diagnostics. Updates
//! are deltas: an absent field leaves the previously reported value untouched, while
//! a present but blank text field clears it.
//!
//! All free-form text is sanitized and capped to [`MAX_TEXT_BYTES`] UTF-8 bytes on the
//! way in. Free-form text, including road names, destination names and maneuver
//! descriptions, is never printed by `Debug` (`destination_name` is shown as
//! `<redacted>`). The maneuver list and charging station list are capped. Nothing
//! here is persisted or logged, and clearing, resetting or dropping the store
//! discards everything for all readers.
//!
//! A [`RouteGuidanceState::NoRouteSetARouteIsNotSet`] update discards all
//! route-specific state (destination, roads, maneuvers, charging stations and EV
//! fields) and keeps only that state. [`RouteGuidanceState::ReroutingRecalculatingTheRoute`]
//! is an ordinary delta: existing fields and maneuvers are kept until the phone
//! updates or clears them, because apps keep sending updates and may reuse
//! maneuver indexes while recalculating.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use catplay_csm::msg::{
    ChargingStationInfoGroup, DestinationChargingInfo, DistanceDisplayUnits, DrivingSide, JunctionType,
    ManeuverState, ManeuverType, RouteGuidanceManeuverInformation, RouteGuidanceState, RouteGuidanceUpdate,
};

use crate::fingerprint::Fingerprint;
use crate::now_playing::sanitize;

/// Upper bound of each stored text field, in UTF-8 bytes.
pub const MAX_TEXT_BYTES: usize = crate::now_playing::MAX_TEXT_BYTES;
/// Upper bound of stored maneuvers.
pub const MAX_MANEUVERS: usize = 32;
/// Upper bound of indexes in the current maneuver list.
pub const MAX_CURRENT_MANEUVERS: usize = 8;
/// Upper bound of stored charging station entries.
pub const MAX_CHARGING_STATIONS: usize = 8;
/// Upper bound of junction element angles per maneuver.
pub const MAX_JUNCTION_ELEMENTS: usize = 16;

/// Lane guidance summary carried by `RouteGuidanceUpdate`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LaneGuidanceSummary {
    /// Index of the lane guidance instruction to display.
    pub current_index: Option<u16>,
    /// Total number of lane guidance instructions for the trip.
    pub total_count: Option<u16>,
    /// Whether lane guidance is presented.
    pub present: Option<bool>,
}

/// Bounded copy of one charging station entry.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChargingStationInfo {
    pub connector_type: catplay_csm::msg::ChargingConnectorTypes,
    pub voltage: u16,
    pub power: u32,
}

impl From<&ChargingStationInfoGroup> for ChargingStationInfo {
    fn from(group: &ChargingStationInfoGroup) -> Self {
        Self {
            connector_type: group.connector_type,
            voltage: group.voltage,
            power: group.power,
        }
    }
}

/// Immutable copy of the most recent maneuver information. `None` means the phone
/// has not reported that field yet.
#[derive(Clone, Default, PartialEq)]
pub struct ManeuverSnapshot {
    index: u16,
    maneuver_description: Option<String>,
    maneuver_type: Option<ManeuverType>,
    after_maneuver_road_name: Option<String>,
    distance_between_maneuver: Option<u32>,
    distance_between_maneuver_display_string: Option<String>,
    distance_between_maneuver_display_units: Option<DistanceDisplayUnits>,
    driving_side: Option<DrivingSide>,
    junction_type: Option<JunctionType>,
    junction_element_angle: Vec<i16>,
    junction_element_exit_angle: Option<i16>,
    linked_lane_guidance_information: Option<u16>,
    exit_info: Option<String>,
}

impl ManeuverSnapshot {
    pub fn index(&self) -> u16 {
        self.index
    }

    /// Sanitized maneuver description.
    pub fn maneuver_description(&self) -> Option<&str> {
        self.maneuver_description.as_deref()
    }

    pub fn maneuver_type(&self) -> Option<ManeuverType> {
        self.maneuver_type
    }

    /// Sanitized road name after the maneuver.
    pub fn after_maneuver_road_name(&self) -> Option<&str> {
        self.after_maneuver_road_name.as_deref()
    }

    pub fn distance_between_maneuver(&self) -> Option<u32> {
        self.distance_between_maneuver
    }

    pub fn distance_between_maneuver_display_string(&self) -> Option<&str> {
        self.distance_between_maneuver_display_string.as_deref()
    }

    pub fn distance_between_maneuver_display_units(&self) -> Option<DistanceDisplayUnits> {
        self.distance_between_maneuver_display_units
    }

    pub fn driving_side(&self) -> Option<DrivingSide> {
        self.driving_side
    }

    pub fn junction_type(&self) -> Option<JunctionType> {
        self.junction_type
    }

    pub fn junction_element_angle(&self) -> &[i16] {
        &self.junction_element_angle
    }

    pub fn junction_element_exit_angle(&self) -> Option<i16> {
        self.junction_element_exit_angle
    }

    pub fn linked_lane_guidance_information(&self) -> Option<u16> {
        self.linked_lane_guidance_information
    }

    pub fn exit_info(&self) -> Option<&str> {
        self.exit_info.as_deref()
    }
}

impl fmt::Debug for ManeuverSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redact = |value: &Option<String>| value.as_ref().map(|_| "<redacted>");
        f.debug_struct("ManeuverSnapshot")
            .field("index", &self.index)
            .field("maneuver_description", &redact(&self.maneuver_description))
            .field("maneuver_type", &self.maneuver_type)
            .field("after_maneuver_road_name", &redact(&self.after_maneuver_road_name))
            .field("distance_between_maneuver", &self.distance_between_maneuver)
            .field(
                "distance_between_maneuver_display_string",
                &redact(&self.distance_between_maneuver_display_string),
            )
            .field(
                "distance_between_maneuver_display_units",
                &self.distance_between_maneuver_display_units,
            )
            .field("driving_side", &self.driving_side)
            .field("junction_type", &self.junction_type)
            .field("junction_element_angle", &self.junction_element_angle)
            .field("junction_element_exit_angle", &self.junction_element_exit_angle)
            .field("linked_lane_guidance_information", &self.linked_lane_guidance_information)
            .field("exit_info", &redact(&self.exit_info))
            .finish()
    }
}

/// Immutable copy of the last reported route guidance fields. The default value
/// means "nothing known".
#[derive(Clone, Default, PartialEq)]
pub struct RouteGuidanceSnapshot {
    route_guidance_state: Option<RouteGuidanceState>,
    maneuver_state: Option<ManeuverState>,
    current_road_name: Option<String>,
    destination_name: Option<String>,
    estimated_time_of_arrival: Option<u64>,
    time_remaining_to_destination: Option<u64>,
    distance_remaining: Option<u32>,
    distance_remaining_display_string: Option<String>,
    distance_remaining_display_units: Option<DistanceDisplayUnits>,
    distance_remaining_to_next_maneuver: Option<u32>,
    distance_remaining_to_next_maneuver_display_string: Option<String>,
    distance_remaining_to_next_maneuver_display_units: Option<DistanceDisplayUnits>,
    maneuver_current_list: Vec<u16>,
    maneuver_total_count: Option<u16>,
    visible_in_app: Option<bool>,
    lane_guidance_current_index: Option<u16>,
    lane_guidance_total_count: Option<u16>,
    present_lane_guidance: Option<bool>,
    source_name: Option<String>,
    source_supports_route_guidance: Option<bool>,
    destination_time_zone_offset_minutes: Option<i16>,
    destination_charging_info: Option<DestinationChargingInfo>,
    charging_stations: Vec<ChargingStationInfo>,
    arrival_battery_level: Option<u32>,
    departure_battery_level: Option<u32>,
    completed_trip_battery_level: Option<u32>,
    maneuvers: Vec<ManeuverSnapshot>,
}

impl RouteGuidanceSnapshot {
    pub fn route_guidance_state(&self) -> Option<RouteGuidanceState> {
        self.route_guidance_state
    }

    pub fn maneuver_state(&self) -> Option<ManeuverState> {
        self.maneuver_state
    }

    /// Sanitized current road name.
    pub fn current_road_name(&self) -> Option<&str> {
        self.current_road_name.as_deref()
    }

    /// Personal data: never log or export it.
    pub fn destination_name(&self) -> Option<&str> {
        self.destination_name.as_deref()
    }

    /// Unix time in seconds when the destination is expected to be reached.
    pub fn estimated_time_of_arrival(&self) -> Option<u64> {
        self.estimated_time_of_arrival
    }

    /// Seconds remaining to the destination.
    pub fn time_remaining_to_destination(&self) -> Option<u64> {
        self.time_remaining_to_destination
    }

    /// Meters remaining to the end of the trip.
    pub fn distance_remaining(&self) -> Option<u32> {
        self.distance_remaining
    }

    pub fn distance_remaining_display_string(&self) -> Option<&str> {
        self.distance_remaining_display_string.as_deref()
    }

    pub fn distance_remaining_display_units(&self) -> Option<DistanceDisplayUnits> {
        self.distance_remaining_display_units
    }

    /// Meters remaining to the next maneuver.
    pub fn distance_remaining_to_next_maneuver(&self) -> Option<u32> {
        self.distance_remaining_to_next_maneuver
    }

    pub fn distance_remaining_to_next_maneuver_display_string(&self) -> Option<&str> {
        self.distance_remaining_to_next_maneuver_display_string.as_deref()
    }

    pub fn distance_remaining_to_next_maneuver_display_units(&self) -> Option<DistanceDisplayUnits> {
        self.distance_remaining_to_next_maneuver_display_units
    }

    /// Indexes of the upcoming maneuvers, first to be executed first.
    pub fn maneuver_current_list(&self) -> &[u16] {
        &self.maneuver_current_list
    }

    pub fn maneuver_total_count(&self) -> Option<u16> {
        self.maneuver_total_count
    }

    pub fn route_guidance_visible_in_app(&self) -> Option<bool> {
        self.visible_in_app
    }

    pub fn lane_guidance(&self) -> LaneGuidanceSummary {
        LaneGuidanceSummary {
            current_index: self.lane_guidance_current_index,
            total_count: self.lane_guidance_total_count,
            present: self.present_lane_guidance,
        }
    }

    pub fn source_name(&self) -> Option<&str> {
        self.source_name.as_deref()
    }

    pub fn source_supports_route_guidance(&self) -> Option<bool> {
        self.source_supports_route_guidance
    }

    pub fn destination_time_zone_offset_minutes(&self) -> Option<i16> {
        self.destination_time_zone_offset_minutes
    }

    pub fn destination_charging_info(&self) -> Option<DestinationChargingInfo> {
        self.destination_charging_info
    }

    pub fn charging_stations(&self) -> &[ChargingStationInfo] {
        &self.charging_stations
    }

    /// Expected battery level at the destination, in watt-hours.
    pub fn arrival_battery_level(&self) -> Option<u32> {
        self.arrival_battery_level
    }

    /// Expected battery level when departing the destination, in watt-hours.
    pub fn departure_battery_level(&self) -> Option<u32> {
        self.departure_battery_level
    }

    /// Expected battery level at the last destination of the trip, in watt-hours.
    pub fn completed_trip_battery_level(&self) -> Option<u32> {
        self.completed_trip_battery_level
    }

    /// All stored maneuvers in insertion order.
    pub fn maneuvers(&self) -> &[ManeuverSnapshot] {
        &self.maneuvers
    }

    pub fn maneuver(&self, index: u16) -> Option<&ManeuverSnapshot> {
        self.maneuvers.iter().find(|maneuver| maneuver.index == index)
    }

    /// Maneuver referenced by the first entry of the current maneuver list.
    pub fn current_maneuver(&self) -> Option<&ManeuverSnapshot> {
        let index = *self.maneuver_current_list.first()?;
        self.maneuver(index)
    }

    /// Convenience accessor for the current maneuver type.
    pub fn maneuver_type(&self) -> Option<ManeuverType> {
        self.current_maneuver().and_then(ManeuverSnapshot::maneuver_type)
    }

    /// Convenience accessor for the current maneuver description.
    pub fn maneuver_description(&self) -> Option<&str> {
        self.current_maneuver().and_then(ManeuverSnapshot::maneuver_description)
    }

    /// Convenience accessor for the current maneuver's after-maneuver road name.
    pub fn after_maneuver_road_name(&self) -> Option<&str> {
        self.current_maneuver().and_then(ManeuverSnapshot::after_maneuver_road_name)
    }

    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Lightweight change fingerprint covering the route, maneuvers and
    /// charging metadata without cloning any owned data.
    pub fn fingerprint(&self) -> u64 {
        let mut fp = Fingerprint::new();
        fp.option(self.route_guidance_state.map(u8::from), |fp, value| fp.u8(value));
        fp.option(self.maneuver_state.map(u8::from), |fp, value| fp.u8(value));
        fp.opt_str(self.current_road_name.as_deref());
        fp.opt_str(self.destination_name.as_deref());
        fp.option(self.estimated_time_of_arrival, |fp, value| fp.u64(value));
        fp.option(self.time_remaining_to_destination, |fp, value| fp.u64(value));
        fp.option(self.distance_remaining, |fp, value| fp.u32(value));
        fp.opt_str(self.distance_remaining_display_string.as_deref());
        fp.option(self.distance_remaining_display_units.map(u8::from), |fp, value| fp.u8(value));
        fp.option(self.distance_remaining_to_next_maneuver, |fp, value| fp.u32(value));
        fp.opt_str(
            self.distance_remaining_to_next_maneuver_display_string
                .as_deref(),
        );
        fp.option(
            self.distance_remaining_to_next_maneuver_display_units
                .map(u8::from),
            |fp, value| fp.u8(value),
        );
        fp.u64(self.maneuver_current_list.len() as u64);
        for &index in &self.maneuver_current_list {
            fp.u16(index);
        }
        fp.option(self.maneuver_total_count, |fp, value| fp.u16(value));
        fp.option(self.visible_in_app, |fp, value| fp.bool(value));
        fp.option(self.lane_guidance_current_index, |fp, value| fp.u16(value));
        fp.option(self.lane_guidance_total_count, |fp, value| fp.u16(value));
        fp.option(self.present_lane_guidance, |fp, value| fp.bool(value));
        fp.opt_str(self.source_name.as_deref());
        fp.option(self.source_supports_route_guidance, |fp, value| fp.bool(value));
        fp.option(self.destination_time_zone_offset_minutes, |fp, value| fp.i16(value));
        fp.option(self.destination_charging_info.map(u8::from), |fp, value| fp.u8(value));
        fp.u64(self.charging_stations.len() as u64);
        for station in &self.charging_stations {
            fp.u8(u8::from(station.connector_type));
            fp.u16(station.voltage);
            fp.u32(station.power);
        }
        fp.option(self.arrival_battery_level, |fp, value| fp.u32(value));
        fp.option(self.departure_battery_level, |fp, value| fp.u32(value));
        fp.option(self.completed_trip_battery_level, |fp, value| fp.u32(value));
        fp.u64(self.maneuvers.len() as u64);
        for maneuver in &self.maneuvers {
            fp.u16(maneuver.index);
            fp.opt_str(maneuver.maneuver_description.as_deref());
            fp.option(maneuver.maneuver_type.map(u8::from), |fp, value| fp.u8(value));
            fp.opt_str(maneuver.after_maneuver_road_name.as_deref());
            fp.option(maneuver.distance_between_maneuver, |fp, value| fp.u32(value));
            fp.opt_str(maneuver.distance_between_maneuver_display_string.as_deref());
            fp.option(
                maneuver
                    .distance_between_maneuver_display_units
                    .map(u8::from),
                |fp, value| fp.u8(value),
            );
            fp.option(maneuver.driving_side.map(u8::from), |fp, value| fp.u8(value));
            fp.option(maneuver.junction_type.map(u8::from), |fp, value| fp.u8(value));
            fp.u64(maneuver.junction_element_angle.len() as u64);
            for &angle in &maneuver.junction_element_angle {
                fp.i16(angle);
            }
            fp.option(maneuver.junction_element_exit_angle, |fp, value| fp.i16(value));
            fp.option(maneuver.linked_lane_guidance_information, |fp, value| fp.u16(value));
            fp.opt_str(maneuver.exit_info.as_deref());
        }
        fp.finish()
    }
}

impl fmt::Debug for RouteGuidanceSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redact = |value: &Option<String>| value.as_ref().map(|_| "<redacted>");
        f.debug_struct("RouteGuidanceSnapshot")
            .field("route_guidance_state", &self.route_guidance_state)
            .field("maneuver_state", &self.maneuver_state)
            .field("current_road_name", &redact(&self.current_road_name))
            .field("destination_name", &redact(&self.destination_name))
            .field("estimated_time_of_arrival", &self.estimated_time_of_arrival)
            .field("time_remaining_to_destination", &self.time_remaining_to_destination)
            .field("distance_remaining", &self.distance_remaining)
            .field(
                "distance_remaining_display_string",
                &redact(&self.distance_remaining_display_string),
            )
            .field("distance_remaining_display_units", &self.distance_remaining_display_units)
            .field(
                "distance_remaining_to_next_maneuver",
                &self.distance_remaining_to_next_maneuver,
            )
            .field(
                "distance_remaining_to_next_maneuver_display_string",
                &redact(&self.distance_remaining_to_next_maneuver_display_string),
            )
            .field(
                "distance_remaining_to_next_maneuver_display_units",
                &self.distance_remaining_to_next_maneuver_display_units,
            )
            .field("maneuver_current_list", &self.maneuver_current_list)
            .field("maneuver_total_count", &self.maneuver_total_count)
            .field("visible_in_app", &self.visible_in_app)
            .field("lane_guidance_current_index", &self.lane_guidance_current_index)
            .field("lane_guidance_total_count", &self.lane_guidance_total_count)
            .field("present_lane_guidance", &self.present_lane_guidance)
            .field("source_name", &redact(&self.source_name))
            .field("source_supports_route_guidance", &self.source_supports_route_guidance)
            .field(
                "destination_time_zone_offset_minutes",
                &self.destination_time_zone_offset_minutes,
            )
            .field("destination_charging_info", &self.destination_charging_info)
            .field("charging_stations", &self.charging_stations)
            .field("arrival_battery_level", &self.arrival_battery_level)
            .field("departure_battery_level", &self.departure_battery_level)
            .field("completed_trip_battery_level", &self.completed_trip_battery_level)
            .field("maneuvers", &self.maneuvers)
            .finish()
    }
}

fn apply_maneuver_delta(maneuver: &mut ManeuverSnapshot, update: &RouteGuidanceManeuverInformation) {
    if let Some(raw) = &update.maneuver_description {
        maneuver.maneuver_description = sanitize(raw);
    }
    if let Some(value) = update.maneuver_type {
        maneuver.maneuver_type = Some(value);
    }
    if let Some(raw) = &update.after_maneuver_road_name {
        maneuver.after_maneuver_road_name = sanitize(raw);
    }
    if let Some(value) = update.distance_between_maneuver {
        maneuver.distance_between_maneuver = Some(value);
    }
    if let Some(raw) = &update.distance_between_maneuver_display_string {
        maneuver.distance_between_maneuver_display_string = sanitize(raw);
    }
    if let Some(value) = update.distance_between_maneuver_display_units {
        maneuver.distance_between_maneuver_display_units = Some(value);
    }
    if let Some(value) = update.driving_side {
        maneuver.driving_side = Some(value);
    }
    if let Some(value) = update.junction_type {
        maneuver.junction_type = Some(value);
    }
    if !update.junction_element_angle.is_empty() {
        maneuver.junction_element_angle = update
            .junction_element_angle
            .iter()
            .take(MAX_JUNCTION_ELEMENTS)
            .copied()
            .collect();
    }
    if let Some(value) = update.junction_element_exit_angle {
        maneuver.junction_element_exit_angle = Some(value);
    }
    if let Some(value) = update.linked_lane_guidance_information {
        maneuver.linked_lane_guidance_information = Some(value);
    }
    if let Some(raw) = &update.exit_info {
        maneuver.exit_info = sanitize(raw);
    }
}

fn apply_route_update(snapshot: &mut RouteGuidanceSnapshot, update: &RouteGuidanceUpdate) {
    if update.route_guidance_state == Some(RouteGuidanceState::NoRouteSetARouteIsNotSet) {
        // No route: discard everything route-specific, including stale maneuvers
        // that a later route could otherwise inherit by reusing an index.
        *snapshot = RouteGuidanceSnapshot::default();
        snapshot.route_guidance_state = update.route_guidance_state;
        return;
    }
    if let Some(value) = update.route_guidance_state {
        snapshot.route_guidance_state = Some(value);
    }
    if let Some(value) = update.maneuver_state {
        snapshot.maneuver_state = Some(value);
    }
    if let Some(raw) = &update.current_road_name {
        snapshot.current_road_name = sanitize(raw);
    }
    if let Some(raw) = &update.destination_name {
        snapshot.destination_name = sanitize(raw);
    }
    if let Some(value) = update.estimated_time_of_arrival {
        snapshot.estimated_time_of_arrival = Some(value);
    }
    if let Some(value) = update.time_remaining_to_destination {
        snapshot.time_remaining_to_destination = Some(value);
    }
    if let Some(value) = update.distance_remaining {
        snapshot.distance_remaining = Some(value);
    }
    if let Some(raw) = &update.distance_remaining_display_string {
        snapshot.distance_remaining_display_string = sanitize(raw);
    }
    if let Some(value) = update.distance_remaining_display_units {
        snapshot.distance_remaining_display_units = Some(value);
    }
    if let Some(value) = update.distance_remaining_to_next_maneuver {
        snapshot.distance_remaining_to_next_maneuver = Some(value);
    }
    if let Some(raw) = &update.distance_remaining_to_next_maneuver_display_string {
        snapshot.distance_remaining_to_next_maneuver_display_string = sanitize(raw);
    }
    if let Some(value) = update.distance_remaining_to_next_maneuver_display_units {
        snapshot.distance_remaining_to_next_maneuver_display_units = Some(value);
    }
    if let Some(list) = &update.route_guidance_maneuver_current_list {
        snapshot.maneuver_current_list =
            list.iter().take(MAX_CURRENT_MANEUVERS).copied().collect();
    }
    if let Some(value) = update.route_guidance_maneuver_total_count {
        snapshot.maneuver_total_count = Some(value);
    }
    if let Some(value) = update.route_guidance_visible_in_app {
        snapshot.visible_in_app = Some(value);
    }
    if let Some(value) = update.lane_guidance_current_index {
        snapshot.lane_guidance_current_index = Some(value);
    }
    if let Some(value) = update.lane_guidance_total_count {
        snapshot.lane_guidance_total_count = Some(value);
    }
    if let Some(value) = update.present_lane_guidance {
        snapshot.present_lane_guidance = Some(value);
    }
    if let Some(raw) = &update.source_name {
        snapshot.source_name = sanitize(raw);
    }
    if let Some(value) = update.source_supports_route_guidance {
        snapshot.source_supports_route_guidance = Some(value);
    }
    if let Some(value) = update.destination_time_zone_offset_minutes {
        snapshot.destination_time_zone_offset_minutes = Some(value);
    }
    if let Some(value) = update.destination_charging_info {
        snapshot.destination_charging_info = Some(value);
    }
    if !update.charging_station_info_group.is_empty() {
        snapshot.charging_stations = update
            .charging_station_info_group
            .iter()
            .take(MAX_CHARGING_STATIONS)
            .map(ChargingStationInfo::from)
            .collect();
    }
    if let Some(value) = update.arrival_battery_level {
        snapshot.arrival_battery_level = Some(value);
    }
    if let Some(value) = update.departure_battery_level {
        snapshot.departure_battery_level = Some(value);
    }
    if let Some(value) = update.completed_trip_battery_level {
        snapshot.completed_trip_battery_level = Some(value);
    }
    if update.destination_charging_info == Some(DestinationChargingInfo::NotAChargingStation) {
        snapshot.charging_stations.clear();
    }
}

fn apply_maneuver(snapshot: &mut RouteGuidanceSnapshot, update: &RouteGuidanceManeuverInformation) {
    if let Some(existing) = snapshot.maneuvers.iter_mut().find(|m| m.index == update.index) {
        apply_maneuver_delta(existing, update);
        return;
    }
    if snapshot.maneuvers.len() == MAX_MANEUVERS {
        // Never evict a maneuver the current maneuver list still points at.
        let protected = &snapshot.maneuver_current_list;
        let Some(position) = snapshot
            .maneuvers
            .iter()
            .position(|maneuver| !protected.contains(&maneuver.index))
        else {
            return;
        };
        snapshot.maneuvers.remove(position);
    }
    let mut maneuver = ManeuverSnapshot { index: update.index, ..Default::default() };
    apply_maneuver_delta(&mut maneuver, update);
    snapshot.maneuvers.push(maneuver);
}

fn lock(state: &Mutex<RouteGuidanceSnapshot>) -> MutexGuard<'_, RouteGuidanceSnapshot> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Write side. Not cloneable, so there is a single producer.
#[derive(Default)]
pub struct RouteGuidanceStore {
    state: Arc<Mutex<RouteGuidanceSnapshot>>,
}

impl RouteGuidanceStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reader(&self) -> RouteGuidanceReader {
        RouteGuidanceReader { state: self.state.clone() }
    }

    /// Applies a `RouteGuidanceUpdate` delta. Fields absent from the update stay
    /// unchanged, except a `NoRouteSet` state which discards all route-specific
    /// state. `Rerouting` is an ordinary delta and keeps existing state until the
    /// phone updates or clears it.
    pub fn apply(&self, update: &RouteGuidanceUpdate) {
        apply_route_update(&mut lock(&self.state), update);
    }

    /// Applies a `RouteGuidanceManeuverInformation` delta for its maneuver index.
    pub fn apply_maneuver(&self, update: &RouteGuidanceManeuverInformation) {
        apply_maneuver(&mut lock(&self.state), update);
    }

    /// Route guidance stopped or the phone disconnected; discard everything.
    pub fn clear(&self) {
        *lock(&self.state) = RouteGuidanceSnapshot::default();
    }

    /// Alias for [`Self::clear`].
    pub fn reset(&self) {
        self.clear();
    }
}

/// A dropped producer can never report a disconnect, so its data goes with it.
impl Drop for RouteGuidanceStore {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Read side, cheap to clone and safe to share between threads.
#[derive(Clone)]
pub struct RouteGuidanceReader {
    state: Arc<Mutex<RouteGuidanceSnapshot>>,
}

impl RouteGuidanceReader {
    pub fn snapshot(&self) -> RouteGuidanceSnapshot {
        lock(&self.state).clone()
    }

    /// Lightweight change fingerprint; nothing is allocated.
    pub fn fingerprint(&self) -> u64 {
        lock(&self.state).fingerprint()
    }
}

#[cfg(test)]
mod tests {
    use catplay_csm::decoder::CsmPacked;
    use catplay_csm::msg::{ChargingConnectorTypes, ChargingStationInfoGroup, ManeuverType};

    use super::*;

    fn full_route_update() -> RouteGuidanceUpdate {
        RouteGuidanceUpdate {
            route_guidance_display_component_id: vec![1],
            route_guidance_state: Some(RouteGuidanceState::RouteSetARouteIsSet),
            maneuver_state: Some(ManeuverState::PrepareNotificationThatManeuverIsInTheImmediateFuture),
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
            route_guidance_maneuver_current_list: Some(CsmPacked::from(vec![1u16, 2u16])),
            route_guidance_maneuver_total_count: Some(5),
            route_guidance_visible_in_app: Some(true),
            lane_guidance_current_index: Some(2),
            lane_guidance_total_count: Some(4),
            present_lane_guidance: Some(true),
            source_name: Some("Synthetic Nav".into()),
            source_supports_route_guidance: Some(true),
            destination_time_zone_offset_minutes: Some(480),
            destination_charging_info: Some(DestinationChargingInfo::Value3),
            charging_station_info_group: vec![
                ChargingStationInfoGroup {
                    connector_type: ChargingConnectorTypes::GbTDc,
                    voltage: 800,
                    power: 120_000,
                },
                ChargingStationInfoGroup {
                    connector_type: ChargingConnectorTypes::NacsDc,
                    voltage: 400,
                    power: 250_000,
                },
            ],
            arrival_battery_level: Some(62_000),
            departure_battery_level: Some(78_000),
            completed_trip_battery_level: Some(55_000),
        }
    }

    fn full_maneuver_update(index: u16) -> RouteGuidanceManeuverInformation {
        RouteGuidanceManeuverInformation {
            route_guidance_display_component_id: 1,
            index,
            maneuver_description: Some("Turn left".into()),
            maneuver_type: Some(ManeuverType::LeftTurnAngleIsBetween45And135Degrees),
            after_maneuver_road_name: Some("Synthetic Next Road".into()),
            distance_between_maneuver: Some(700),
            distance_between_maneuver_display_string: Some("700 m".into()),
            distance_between_maneuver_display_units: Some(DistanceDisplayUnits::M),
            driving_side: Some(DrivingSide::RightOrAntiClockwiseForRoundabouts),
            junction_type: Some(JunctionType::Value0),
            junction_element_angle: vec![-45, 0, 45],
            junction_element_exit_angle: Some(30),
            linked_lane_guidance_information: Some(2),
            exit_info: Some("Exit 7".into()),
        }
    }

    #[test]
    fn starts_empty_and_never_invents_fields() {
        let store = RouteGuidanceStore::new();
        let reader = store.reader();
        assert_eq!(reader.snapshot(), RouteGuidanceSnapshot::default());
        assert!(reader.snapshot().is_empty());

        store.apply(&RouteGuidanceUpdate::default());
        assert!(reader.snapshot().is_empty(), "an empty delta reports nothing");
        assert_eq!(reader.snapshot().route_guidance_state(), None);
        assert_eq!(reader.snapshot().destination_name(), None);
        assert!(reader.snapshot().current_maneuver().is_none());
    }

    #[test]
    fn applies_active_route_and_lane_summary() {
        let store = RouteGuidanceStore::new();
        let reader = store.reader();
        store.apply(&full_route_update());
        let s = reader.snapshot();

        assert!(!s.is_empty());
        assert_eq!(s.route_guidance_state(), Some(RouteGuidanceState::RouteSetARouteIsSet));
        assert_eq!(
            s.maneuver_state(),
            Some(ManeuverState::PrepareNotificationThatManeuverIsInTheImmediateFuture)
        );
        assert_eq!(s.current_road_name(), Some("Synthetic Current Road"));
        assert_eq!(s.destination_name(), Some("Synthetic Secret Destination"));
        assert_eq!(s.estimated_time_of_arrival(), Some(1_767_225_600));
        assert_eq!(s.time_remaining_to_destination(), Some(1_800));
        assert_eq!(s.distance_remaining(), Some(12_345));
        assert_eq!(s.distance_remaining_display_string(), Some("12 km"));
        assert_eq!(s.distance_remaining_display_units(), Some(DistanceDisplayUnits::Km));
        assert_eq!(s.distance_remaining_to_next_maneuver(), Some(450));
        assert_eq!(s.distance_remaining_to_next_maneuver_display_string(), Some("450 m"));
        assert_eq!(
            s.distance_remaining_to_next_maneuver_display_units(),
            Some(DistanceDisplayUnits::M)
        );
        assert_eq!(s.maneuver_current_list(), &[1, 2]);
        assert_eq!(s.maneuver_total_count(), Some(5));
        assert_eq!(s.route_guidance_visible_in_app(), Some(true));
        assert_eq!(
            s.lane_guidance(),
            LaneGuidanceSummary {
                current_index: Some(2),
                total_count: Some(4),
                present: Some(true),
            }
        );
        assert_eq!(s.source_name(), Some("Synthetic Nav"));
        assert_eq!(s.source_supports_route_guidance(), Some(true));
        assert_eq!(s.destination_time_zone_offset_minutes(), Some(480));
    }

    #[test]
    fn applies_maneuver_updates_and_resolves_current_maneuver() {
        let store = RouteGuidanceStore::new();
        let reader = store.reader();
        store.apply(&full_route_update());
        assert!(reader.snapshot().current_maneuver().is_none());

        store.apply_maneuver(&full_maneuver_update(1));
        store.apply_maneuver(&RouteGuidanceManeuverInformation {
            index: 2,
            maneuver_description: Some("Continue".into()),
            maneuver_type: Some(ManeuverType::ContinueToFollowTheRoadTheVehicleIsCurrentlyOn),
            ..Default::default()
        });

        let s = reader.snapshot();
        assert_eq!(s.maneuvers().len(), 2);
        let current = s.current_maneuver().unwrap();
        assert_eq!(current.index(), 1);
        assert_eq!(current.maneuver_description(), Some("Turn left"));
        assert_eq!(current.maneuver_type(), Some(ManeuverType::LeftTurnAngleIsBetween45And135Degrees));
        assert_eq!(current.after_maneuver_road_name(), Some("Synthetic Next Road"));
        assert_eq!(current.distance_between_maneuver(), Some(700));
        assert_eq!(current.distance_between_maneuver_display_string(), Some("700 m"));
        assert_eq!(current.distance_between_maneuver_display_units(), Some(DistanceDisplayUnits::M));
        assert_eq!(current.driving_side(), Some(DrivingSide::RightOrAntiClockwiseForRoundabouts));
        assert_eq!(current.junction_type(), Some(JunctionType::Value0));
        assert_eq!(current.junction_element_angle(), &[-45, 0, 45]);
        assert_eq!(current.junction_element_exit_angle(), Some(30));
        assert_eq!(current.linked_lane_guidance_information(), Some(2));
        assert_eq!(current.exit_info(), Some("Exit 7"));

        // Top-level convenience getters follow the current maneuver.
        assert_eq!(s.maneuver_type(), Some(ManeuverType::LeftTurnAngleIsBetween45And135Degrees));
        assert_eq!(s.maneuver_description(), Some("Turn left"));
        assert_eq!(s.after_maneuver_road_name(), Some("Synthetic Next Road"));
        assert_eq!(s.maneuver(2).unwrap().maneuver_type(), Some(ManeuverType::ContinueToFollowTheRoadTheVehicleIsCurrentlyOn));

        // A delta for the same index keeps unreported fields.
        store.apply_maneuver(&RouteGuidanceManeuverInformation {
            index: 1,
            maneuver_description: Some("Bear left".into()),
            ..Default::default()
        });
        let updated = reader.snapshot();
        let m = updated.maneuver(1).unwrap();
        assert_eq!(m.maneuver_description(), Some("Bear left"));
        assert_eq!(m.after_maneuver_road_name(), Some("Synthetic Next Road"));
        assert_eq!(m.maneuver_type(), Some(ManeuverType::LeftTurnAngleIsBetween45And135Degrees));

        // Present but blank text clears the field.
        store.apply_maneuver(&RouteGuidanceManeuverInformation {
            index: 2,
            maneuver_description: Some(" \u{202E}\0 ".into()),
            ..Default::default()
        });
        assert_eq!(reader.snapshot().maneuver(2).unwrap().maneuver_description(), None);

        // Changing the current list switches the selected maneuver.
        store.apply(&RouteGuidanceUpdate {
            route_guidance_maneuver_current_list: Some(CsmPacked::from(vec![2u16])),
            ..Default::default()
        });
        assert_eq!(reader.snapshot().current_maneuver().unwrap().index(), 2);
    }

    #[test]
    fn maneuver_and_station_lists_are_bounded() {
        let store = RouteGuidanceStore::new();
        let reader = store.reader();
        for index in 0..(MAX_MANEUVERS as u16 * 3) {
            store.apply_maneuver(&RouteGuidanceManeuverInformation {
                index,
                maneuver_description: Some(format!("Maneuver {index}")),
                ..Default::default()
            });
        }
        let s = reader.snapshot();
        assert_eq!(s.maneuvers().len(), MAX_MANEUVERS);
        assert_eq!(s.maneuvers().last().unwrap().index(), (MAX_MANEUVERS as u16 * 3) - 1);

        let mut stations = vec![
            ChargingStationInfoGroup {
                connector_type: ChargingConnectorTypes::Ccs2,
                voltage: 400,
                power: 100_000,
            };
            MAX_CHARGING_STATIONS * 2
        ];
        stations[MAX_CHARGING_STATIONS * 2 - 1].power = 350_000;
        store.apply(&RouteGuidanceUpdate {
            route_guidance_maneuver_current_list: Some(CsmPacked::from(
                (0..(MAX_CURRENT_MANEUVERS as u16 + 4)).collect::<Vec<_>>(),
            )),
            charging_station_info_group: stations,
            ..Default::default()
        });
        let s = reader.snapshot();
        assert_eq!(s.charging_stations().len(), MAX_CHARGING_STATIONS);
        assert_eq!(s.maneuver_current_list().len(), MAX_CURRENT_MANEUVERS);

        store.apply_maneuver(&RouteGuidanceManeuverInformation {
            index: 0,
            junction_element_angle: (0..(MAX_JUNCTION_ELEMENTS as i16 + 8)).collect(),
            ..Default::default()
        });
        assert_eq!(
            reader.snapshot().maneuver(0).unwrap().junction_element_angle().len(),
            MAX_JUNCTION_ELEMENTS
        );
    }

    #[test]
    fn never_evicts_a_current_maneuver_when_full() {
        let store = RouteGuidanceStore::new();
        let reader = store.reader();
        store.apply(&RouteGuidanceUpdate {
            route_guidance_maneuver_current_list: Some(CsmPacked::from(vec![0u16])),
            ..Default::default()
        });
        for index in 0..=(MAX_MANEUVERS as u16) {
            store.apply_maneuver(&RouteGuidanceManeuverInformation {
                index,
                maneuver_description: Some(format!("Maneuver {index}")),
                ..Default::default()
            });
        }
        let s = reader.snapshot();
        assert_eq!(s.maneuvers().len(), MAX_MANEUVERS);
        assert!(s.maneuver(0).is_some(), "protected maneuver must survive");
        assert_eq!(s.current_maneuver().unwrap().index(), 0);
        assert_eq!(s.current_maneuver().unwrap().maneuver_description(), Some("Maneuver 0"));
        assert_eq!(s.maneuver(MAX_MANEUVERS as u16).unwrap().index(), MAX_MANEUVERS as u16);

        // Every index still in the current list stays protected when a new
        // maneuver evicts the oldest unprotected entry.
        let protected: Vec<u16> = s
            .maneuvers()
            .iter()
            .take(MAX_CURRENT_MANEUVERS)
            .map(|m| m.index())
            .collect();
        store.apply(&RouteGuidanceUpdate {
            route_guidance_maneuver_current_list: Some(CsmPacked::from(protected.clone())),
            ..Default::default()
        });
        store.apply_maneuver(&RouteGuidanceManeuverInformation {
            index: MAX_MANEUVERS as u16 + 10,
            maneuver_description: Some("New maneuver".into()),
            ..Default::default()
        });
        let s = reader.snapshot();
        assert_eq!(s.maneuvers().len(), MAX_MANEUVERS);
        assert!(s.maneuver(MAX_MANEUVERS as u16 + 10).is_some());
        for index in protected {
            assert!(s.maneuver(index).is_some(), "protected index {index} was evicted");
        }
        assert!(s.maneuver(9).is_none(), "oldest unprotected entry is evicted");
        assert_eq!(s.current_maneuver().unwrap().index(), 0);
    }

    #[test]
    fn no_route_set_discards_route_data_and_rerouting_is_a_delta() {
        let store = RouteGuidanceStore::new();
        let reader = store.reader();
        store.apply(&full_route_update());
        store.apply_maneuver(&full_maneuver_update(1));

        // Rerouting is an ordinary delta: held route data stays readable until
        // the phone updates or clears it.
        store.apply(&RouteGuidanceUpdate {
            route_guidance_state: Some(RouteGuidanceState::ReroutingRecalculatingTheRoute),
            ..Default::default()
        });
        let s = reader.snapshot();
        assert_eq!(s.route_guidance_state(), Some(RouteGuidanceState::ReroutingRecalculatingTheRoute));
        assert_eq!(s.destination_name(), Some("Synthetic Secret Destination"));
        assert_eq!(s.arrival_battery_level(), Some(62_000));
        assert_eq!(s.maneuvers().len(), 1);

        // NoRouteSet discards all route-specific data, even fields present in the
        // same update.
        store.apply(&RouteGuidanceUpdate {
            route_guidance_state: Some(RouteGuidanceState::NoRouteSetARouteIsNotSet),
            destination_name: Some("Stale Destination".into()),
            current_road_name: Some("Stale Road".into()),
            route_guidance_maneuver_current_list: Some(CsmPacked::from(vec![1u16])),
            charging_station_info_group: vec![ChargingStationInfoGroup {
                connector_type: ChargingConnectorTypes::Ccs2,
                voltage: 400,
                power: 150_000,
            }],
            arrival_battery_level: Some(10_000),
            departure_battery_level: Some(20_000),
            completed_trip_battery_level: Some(30_000),
            ..Default::default()
        });
        let s = reader.snapshot();
        assert_eq!(s.route_guidance_state(), Some(RouteGuidanceState::NoRouteSetARouteIsNotSet));
        assert_eq!(s.destination_name(), None);
        assert_eq!(s.current_road_name(), None);
        assert!(s.maneuvers().is_empty());
        assert!(s.maneuver_current_list().is_empty());
        assert!(s.charging_stations().is_empty());
        assert_eq!(s.arrival_battery_level(), None);
        assert_eq!(s.departure_battery_level(), None);
        assert_eq!(s.completed_trip_battery_level(), None);
        assert_eq!(s.destination_charging_info(), None);

        // A later route reusing maneuver index 1 must not inherit stale fields.
        store.apply(&RouteGuidanceUpdate {
            route_guidance_state: Some(RouteGuidanceState::RouteSetARouteIsSet),
            route_guidance_maneuver_current_list: Some(CsmPacked::from(vec![1u16])),
            ..Default::default()
        });
        store.apply_maneuver(&RouteGuidanceManeuverInformation {
            index: 1,
            maneuver_description: Some("Fresh maneuver".into()),
            ..Default::default()
        });
        let fresh = reader.snapshot();
        let m = fresh.maneuver(1).unwrap();
        assert_eq!(m.maneuver_description(), Some("Fresh maneuver"));
        assert_eq!(m.maneuver_type(), None);
        assert_eq!(m.after_maneuver_road_name(), None);
        assert_eq!(m.exit_info(), None);
    }

    #[test]
    fn applies_ev_fields_when_present() {
        let store = RouteGuidanceStore::new();
        let reader = store.reader();
        store.apply(&full_route_update());
        let s = reader.snapshot();
        assert_eq!(s.destination_charging_info(), Some(DestinationChargingInfo::Value3));
        assert_eq!(s.arrival_battery_level(), Some(62_000));
        assert_eq!(s.departure_battery_level(), Some(78_000));
        assert_eq!(s.completed_trip_battery_level(), Some(55_000));
        assert_eq!(
            s.charging_stations(),
            &[
                ChargingStationInfo {
                    connector_type: ChargingConnectorTypes::GbTDc,
                    voltage: 800,
                    power: 120_000,
                },
                ChargingStationInfo {
                    connector_type: ChargingConnectorTypes::NacsDc,
                    voltage: 400,
                    power: 250_000,
                },
            ]
        );

        // An update without EV fields keeps them.
        store.apply(&RouteGuidanceUpdate {
            route_guidance_state: Some(RouteGuidanceState::ReroutingRecalculatingTheRoute),
            ..Default::default()
        });
        let s = reader.snapshot();
        assert_eq!(s.arrival_battery_level(), Some(62_000));
        assert_eq!(s.departure_battery_level(), Some(78_000));
        assert_eq!(s.charging_stations().len(), 2);

        // EV fields update independently, including zero.
        store.apply(&RouteGuidanceUpdate {
            arrival_battery_level: Some(0),
            departure_battery_level: Some(64_000),
            ..Default::default()
        });
        let s = reader.snapshot();
        assert_eq!(s.arrival_battery_level(), Some(0));
        assert_eq!(s.departure_battery_level(), Some(64_000));
        assert_eq!(s.completed_trip_battery_level(), Some(55_000));

        // Destination no longer a charging station clears the station list.
        store.apply(&RouteGuidanceUpdate {
            destination_charging_info: Some(DestinationChargingInfo::NotAChargingStation),
            ..Default::default()
        });
        let s = reader.snapshot();
        assert_eq!(
            s.destination_charging_info(),
            Some(DestinationChargingInfo::NotAChargingStation)
        );
        assert!(s.charging_stations().is_empty());
        assert_eq!(s.arrival_battery_level(), Some(0), "unrelated EV fields stay");
    }

    #[test]
    fn deltas_keep_unreported_fields_and_blank_text_clears() {
        let store = RouteGuidanceStore::new();
        let reader = store.reader();
        store.apply(&full_route_update());

        store.apply(&RouteGuidanceUpdate {
            maneuver_state: Some(ManeuverState::ExecuteVehicleIsInManeuver),
            distance_remaining: Some(50),
            route_guidance_visible_in_app: Some(false),
            ..Default::default()
        });
        let s = reader.snapshot();
        assert_eq!(s.maneuver_state(), Some(ManeuverState::ExecuteVehicleIsInManeuver));
        assert_eq!(s.distance_remaining(), Some(50));
        assert_eq!(s.route_guidance_visible_in_app(), Some(false));
        assert_eq!(s.route_guidance_state(), Some(RouteGuidanceState::RouteSetARouteIsSet));
        assert_eq!(s.destination_name(), Some("Synthetic Secret Destination"));
        assert_eq!(s.time_remaining_to_destination(), Some(1_800));

        store.apply(&RouteGuidanceUpdate {
            current_road_name: Some(" \u{202E}\0 ".into()),
            destination_name: Some("\n\t".into()),
            ..Default::default()
        });
        let s = reader.snapshot();
        assert_eq!(s.current_road_name(), None);
        assert_eq!(s.destination_name(), None);
        assert_eq!(s.source_name(), Some("Synthetic Nav"));
    }

    #[test]
    fn text_is_sanitized_truncated_and_debug_redacts_pii() {
        let store = RouteGuidanceStore::new();
        let reader = store.reader();
        let long = format!("Secret\u{202E}\n\0{}", "x".repeat(4 * MAX_TEXT_BYTES));
        let update = RouteGuidanceUpdate {
            current_road_name: Some(long.clone()),
            destination_name: Some(format!("Private Home {}", "y".repeat(2 * MAX_TEXT_BYTES))),
            distance_remaining_display_string: Some(long.clone()),
            distance_remaining_to_next_maneuver_display_string: Some(long.clone()),
            source_name: Some(long.clone()),
            ..Default::default()
        };
        store.apply(&update);
        store.apply_maneuver(&RouteGuidanceManeuverInformation {
            index: 1,
            maneuver_description: Some(long.clone()),
            after_maneuver_road_name: Some(long.clone()),
            distance_between_maneuver_display_string: Some(long.clone()),
            exit_info: Some(long.clone()),
            ..Default::default()
        });
        store.apply(&RouteGuidanceUpdate {
            route_guidance_maneuver_current_list: Some(CsmPacked::from(vec![1u16])),
            ..Default::default()
        });
        let s = reader.snapshot();

        for value in [
            s.current_road_name().unwrap(),
            s.destination_name().unwrap(),
            s.distance_remaining_display_string().unwrap(),
            s.distance_remaining_to_next_maneuver_display_string().unwrap(),
            s.source_name().unwrap(),
        ] {
            assert!(value.len() <= MAX_TEXT_BYTES);
            assert!(!value.contains('\u{202E}'));
            assert!(!value.contains('\0'));
            assert!(!value.contains('\n'));
        }
        assert!(s.current_road_name().unwrap().starts_with("Secret x"));
        assert!(s.destination_name().unwrap().starts_with("Private Home y"));
        let m = s.current_maneuver().unwrap();
        for value in [
            m.maneuver_description().unwrap(),
            m.after_maneuver_road_name().unwrap(),
            m.distance_between_maneuver_display_string().unwrap(),
            m.exit_info().unwrap(),
        ] {
            assert!(value.len() <= MAX_TEXT_BYTES);
            assert!(!value.contains('\u{202E}'));
            assert!(!value.contains('\0'));
        }

        let debug = format!("{s:?}");
        assert!(debug.contains("<redacted>"), "{debug}");
        for private in ["Secret", "Private Home", "Synthetic", "xxxx"] {
            assert!(!debug.contains(private), "{debug}");
        }
        let maneuver_debug = format!("{m:?}");
        assert!(maneuver_debug.contains("<redacted>"), "{maneuver_debug}");
        for private in ["Secret", "xxxx", "Private"] {
            assert!(!maneuver_debug.contains(private), "{maneuver_debug}");
        }

        // A multibyte character straddling the byte limit is dropped whole.
        let straddling = format!("{}é", "a".repeat(MAX_TEXT_BYTES - 1));
        store.apply(&RouteGuidanceUpdate {
            current_road_name: Some(straddling),
            ..Default::default()
        });
        let truncated = reader.snapshot();
        assert_eq!(
            truncated.current_road_name(),
            Some("a".repeat(MAX_TEXT_BYTES - 1).as_str())
        );
        assert_eq!(truncated.current_road_name().unwrap().len(), MAX_TEXT_BYTES - 1);
    }

    #[test]
    fn readers_share_state_and_clear_reset_and_drop_discard_everything() {
        let store = RouteGuidanceStore::new();
        let reader = store.reader();
        let second = reader.clone();
        store.apply(&full_route_update());
        store.apply_maneuver(&full_maneuver_update(1));
        assert_eq!(reader.snapshot(), second.snapshot());
        assert_eq!(second.snapshot().destination_name(), Some("Synthetic Secret Destination"));

        store.clear();
        assert!(reader.snapshot().is_empty());
        assert!(second.snapshot().is_empty());
        assert!(second.snapshot().maneuvers().is_empty());

        store.apply(&RouteGuidanceUpdate {
            current_road_name: Some("Other Road".into()),
            ..Default::default()
        });
        store.apply_maneuver(&full_maneuver_update(1));
        assert_eq!(reader.snapshot().current_road_name(), Some("Other Road"));
        store.reset();
        assert!(reader.snapshot().is_empty());
        assert!(second.snapshot().is_empty());

        store.apply(&full_route_update());
        store.apply_maneuver(&full_maneuver_update(1));
        drop(store);
        assert_eq!(reader.snapshot(), RouteGuidanceSnapshot::default());
        assert_eq!(second.snapshot(), RouteGuidanceSnapshot::default());
    }
}
