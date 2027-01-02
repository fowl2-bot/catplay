//! Bounded, privacy-safe vehicle data model, store and opt-in deterministic emulator.
//!
//! One [`VehicleDataStore`] is owned by whoever reads vehicle telemetry and hands
//! out cloneable [`VehicleDataReader`]s for gating, widgets and diagnostics. The
//! store holds only fixed-size scalars and enums; there are no identifiers, no
//! VIN, no plate and no owner strings, so neither `Debug` nor `Serialize` can
//! leak personal data.
//!
//! Updates are deltas: an absent field leaves the previously reported value
//! untouched. Numeric inputs are range-clamped or rejected: non-finite floats
//! (NaN, infinities) are ignored, speeds are clamped to
//! `0..=MAX_SPEED_KPH`, temperatures to `MIN_OUTSIDE_TEMP_C..=MAX_OUTSIDE_TEMP_C`
//! and percentages to `0..=100`.
//!
//! [`VehicleDataSource::Car`] always wins over [`VehicleDataSource::Emulated`].
//! Emulated updates are ignored while car data is held; when the first car update
//! arrives it replaces the emulated snapshot so stale emulated values never
//! masquerade as car data. [`VehicleDataStore::clear`], [`VehicleDataStore::reset`]
//! and dropping the store discard everything for all readers.
//!
//! [`VehicleDataEmulator`] is opt-in: [`VehicleDataEmulator::from_env`] returns
//! `Some` only when `CATPLAY_VEHICLE_EMULATOR=1` (default off). Its presets are
//! deterministic constants, so gating (parked/driving), limited UI and
//! VideoPlayback tests on cars that never report vehicle data are repeatable.

use std::fmt::Write as _;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

/// Environment variable that opts in to the deterministic emulator. Exactly
/// `1` enables it; unset or any other value leaves it off.
pub const EMULATOR_ENV: &str = "CATPLAY_VEHICLE_EMULATOR";
/// Fixed timestamp used by every emulator preset (2026-01-01T00:00:00Z, Unix ms).
pub const EMULATOR_UPDATED_AT_MS: u64 = 1_767_225_600_000;
/// Highest accepted speed in km/h; faster reports are clamped.
pub const MAX_SPEED_KPH: f32 = 400.0;
/// Lowest accepted speed in km/h; negative reports are clamped to zero.
pub const MIN_SPEED_KPH: f32 = 0.0;
/// Lowest accepted outside temperature in degrees Celsius.
pub const MIN_OUTSIDE_TEMP_C: f32 = -60.0;
/// Highest accepted outside temperature in degrees Celsius.
pub const MAX_OUTSIDE_TEMP_C: f32 = 80.0;
/// Highest accepted battery or fuel percentage.
pub const MAX_PERCENT: u8 = 100;
/// Upper bound of a formatted widget summary in UTF-8 bytes.
pub const MAX_WIDGET_SUMMARY_BYTES: usize = 64;

/// Selected gear, or `Unknown` when the vehicle does not report one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Gear {
    #[default]
    Unknown,
    Park,
    Reverse,
    Neutral,
    Drive,
    Sport,
    Low,
}

/// Where the currently held vehicle data came from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VehicleDataSource {
    Car,
    Emulated,
    #[default]
    Unknown,
}

/// Immutable copy of the last reported vehicle fields.
///
/// All fields are `None`/`Unknown` until a source reports them. `updated_at` is
/// Unix time in milliseconds. The structure has no strings and no identifiers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct VehicleData {
    parked: Option<bool>,
    gear: Option<Gear>,
    speed_kph: Option<f32>,
    range_km: Option<u32>,
    ev_battery_pct: Option<u8>,
    fuel_pct: Option<u8>,
    outside_temp_c: Option<f32>,
    source: VehicleDataSource,
    updated_at: Option<u64>,
}

impl VehicleData {
    /// Whether the vehicle is parked, or `None` when not reported.
    pub fn parked(&self) -> Option<bool> {
        self.parked
    }

    /// Explicit driving gate: `Some(true)` only when the vehicle reports that it
    /// is not parked. Unknown parked state never implies driving or parked.
    pub fn is_driving(&self) -> Option<bool> {
        self.parked.map(|parked| !parked)
    }

    /// Explicit parked gate; never inferred from speed or gear.
    pub fn is_parked(&self) -> Option<bool> {
        self.parked
    }

    pub fn gear(&self) -> Option<Gear> {
        self.gear
    }

    /// Speed in km/h, clamped to [`MIN_SPEED_KPH`]..=[`MAX_SPEED_KPH`].
    pub fn speed_kph(&self) -> Option<f32> {
        self.speed_kph
    }

    /// Remaining range in km.
    pub fn range_km(&self) -> Option<u32> {
        self.range_km
    }

    /// Electric battery percentage, clamped to 0..=100.
    pub fn ev_battery_pct(&self) -> Option<u8> {
        self.ev_battery_pct
    }

    /// Fuel percentage, clamped to 0..=100.
    pub fn fuel_pct(&self) -> Option<u8> {
        self.fuel_pct
    }

    /// Outside temperature in degrees Celsius, clamped to
    /// [`MIN_OUTSIDE_TEMP_C`]..=[`MAX_OUTSIDE_TEMP_C`].
    pub fn outside_temp_c(&self) -> Option<f32> {
        self.outside_temp_c
    }

    pub fn source(&self) -> VehicleDataSource {
        self.source
    }

    /// Unix time in milliseconds of the last accepted update.
    pub fn updated_at(&self) -> Option<u64> {
        self.updated_at
    }

    pub fn is_empty(&self) -> bool {
        self.parked.is_none()
            && self.gear.is_none()
            && self.speed_kph.is_none()
            && self.range_km.is_none()
            && self.ev_battery_pct.is_none()
            && self.fuel_pct.is_none()
            && self.outside_temp_c.is_none()
            && self.updated_at.is_none()
            && self.source == VehicleDataSource::Unknown
    }

    /// Pure, bounded, data-only widget summary derived from this snapshot.
    pub fn widget_summary(&self) -> VehicleWidgetSummary {
        VehicleWidgetSummary {
            text: format_vehicle_widget(self),
            source: self.source,
            parked: self.parked,
            speed_kph: self.speed_kph,
            range_km: self.range_km,
            ev_battery_pct: self.ev_battery_pct,
            fuel_pct: self.fuel_pct,
        }
    }

    /// Bounded JSON document. Every value is a scalar or enum; there is no PII.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }
}

/// A delta of vehicle fields to apply to a store.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct VehicleDataUpdate {
    pub parked: Option<bool>,
    pub gear: Option<Gear>,
    pub speed_kph: Option<f32>,
    pub range_km: Option<u32>,
    pub ev_battery_pct: Option<u8>,
    pub fuel_pct: Option<u8>,
    pub outside_temp_c: Option<f32>,
}

impl VehicleDataUpdate {
    pub fn is_empty(&self) -> bool {
        self.parked.is_none()
            && self.gear.is_none()
            && self.speed_kph.is_none()
            && self.range_km.is_none()
            && self.ev_battery_pct.is_none()
            && self.fuel_pct.is_none()
            && self.outside_temp_c.is_none()
    }
}

/// Rejects non-finite floats and clamps finite ones to the given range.
fn finite_clamped(value: f32, min: f32, max: f32) -> Option<f32> {
    if value.is_finite() { Some(value.clamp(min, max)) } else { None }
}

fn sanitized_update(update: &VehicleDataUpdate) -> VehicleData {
    let mut snapshot = VehicleData::default();
    snapshot.parked = update.parked;
    snapshot.gear = update.gear;
    snapshot.speed_kph =
        update.speed_kph.and_then(|v| finite_clamped(v, MIN_SPEED_KPH, MAX_SPEED_KPH));
    snapshot.range_km = update.range_km;
    snapshot.ev_battery_pct = update.ev_battery_pct.map(|v| v.min(MAX_PERCENT));
    snapshot.fuel_pct = update.fuel_pct.map(|v| v.min(MAX_PERCENT));
    snapshot.outside_temp_c = update
        .outside_temp_c
        .and_then(|v| finite_clamped(v, MIN_OUTSIDE_TEMP_C, MAX_OUTSIDE_TEMP_C));
    snapshot
}

/// Merges the accepted fields of an already sanitized update into `snapshot`.
fn merge_sanitized(snapshot: &mut VehicleData, accepted: &VehicleData) {
    if let Some(parked) = accepted.parked {
        snapshot.parked = Some(parked);
    }
    if let Some(gear) = accepted.gear {
        snapshot.gear = Some(gear);
    }
    if let Some(speed) = accepted.speed_kph {
        snapshot.speed_kph = Some(speed);
    }
    if let Some(range) = accepted.range_km {
        snapshot.range_km = Some(range);
    }
    if let Some(percent) = accepted.ev_battery_pct {
        snapshot.ev_battery_pct = Some(percent);
    }
    if let Some(percent) = accepted.fuel_pct {
        snapshot.fuel_pct = Some(percent);
    }
    if let Some(temp) = accepted.outside_temp_c {
        snapshot.outside_temp_c = Some(temp);
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn lock(state: &Mutex<VehicleData>) -> MutexGuard<'_, VehicleData> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Write side. Not cloneable, so there is a single producer.
#[derive(Default)]
pub struct VehicleDataStore {
    state: Arc<Mutex<VehicleData>>,
}

impl VehicleDataStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reader(&self) -> VehicleDataReader {
        VehicleDataReader { state: self.state.clone() }
    }

    /// Applies a real car update, timestamped with the current Unix time in ms.
    pub fn apply_car(&self, update: &VehicleDataUpdate) {
        self.apply_car_at(update, now_unix_ms());
    }

    /// Applies a real car delta at an explicit timestamp. Empty updates are
    /// ignored. Car data always wins: the first car update discards any emulated
    /// snapshot, and later emulated updates are ignored until [`Self::clear`].
    pub fn apply_car_at(&self, update: &VehicleDataUpdate, updated_at_ms: u64) {
        let accepted = sanitized_update(update);
        if accepted.is_empty() {
            return;
        }
        let mut snapshot = lock(&self.state);
        if snapshot.source == VehicleDataSource::Emulated {
            *snapshot = VehicleData::default();
        }
        merge_sanitized(&mut snapshot, &accepted);
        snapshot.source = VehicleDataSource::Car;
        snapshot.updated_at = Some(updated_at_ms);
    }

    /// Applies a complete emulated preset. Ignored while car data is held.
    /// Returns whether the snapshot was written. Stale emulated fields not
    /// present in the update are cleared because presets are complete snapshots.
    pub fn apply_emulated_at(&self, update: &VehicleDataUpdate, updated_at_ms: u64) -> bool {
        let mut next = sanitized_update(update);
        if next.is_empty() {
            return false;
        }
        let mut snapshot = lock(&self.state);
        if snapshot.source == VehicleDataSource::Car {
            return false;
        }
        next.source = VehicleDataSource::Emulated;
        next.updated_at = Some(updated_at_ms);
        *snapshot = next;
        true
    }

    /// Vehicle source disconnected or the scenario ended; discard everything.
    pub fn clear(&self) {
        *lock(&self.state) = VehicleData::default();
    }

    /// Alias for [`Self::clear`].
    pub fn reset(&self) {
        self.clear();
    }
}

/// A dropped producer can never report a disconnect, so its data goes with it.
impl Drop for VehicleDataStore {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Read side, cheap to clone and safe to share between threads.
#[derive(Clone)]
pub struct VehicleDataReader {
    state: Arc<Mutex<VehicleData>>,
}

impl VehicleDataReader {
    pub fn snapshot(&self) -> VehicleData {
        *lock(&self.state)
    }
}

/// Deterministic preset scenarios for cars that do not report vehicle data.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VehicleScenario {
    Parked,
    CityDriving,
    Highway,
    EvCharging,
}

impl VehicleScenario {
    pub const ALL: [Self; 4] = [Self::Parked, Self::CityDriving, Self::Highway, Self::EvCharging];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Parked => "parked",
            Self::CityDriving => "city_driving",
            Self::Highway => "highway",
            Self::EvCharging => "ev_charging",
        }
    }

    /// Accepts the snake_case name or the Rust variant name (case-insensitive,
    /// with `-` or spaces treated like `_`).
    pub fn parse(value: &str) -> Option<Self> {
        let normalized = value.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        Self::ALL.into_iter().find(|scenario| {
            scenario.as_str() == normalized
                || match scenario {
                    Self::Parked => "parked",
                    Self::CityDriving => "citydriving",
                    Self::Highway => "highway",
                    Self::EvCharging => "evcharging",
                } == normalized
        })
    }

    /// Complete deterministic update for this scenario.
    pub const fn update(self) -> VehicleDataUpdate {
        match self {
            Self::Parked => VehicleDataUpdate {
                parked: Some(true),
                gear: Some(Gear::Park),
                speed_kph: Some(0.0),
                range_km: Some(520),
                ev_battery_pct: Some(82),
                fuel_pct: Some(64),
                outside_temp_c: Some(18.0),
            },
            Self::CityDriving => VehicleDataUpdate {
                parked: Some(false),
                gear: Some(Gear::Drive),
                speed_kph: Some(48.0),
                range_km: Some(505),
                ev_battery_pct: Some(79),
                fuel_pct: Some(61),
                outside_temp_c: Some(20.5),
            },
            Self::Highway => VehicleDataUpdate {
                parked: Some(false),
                gear: Some(Gear::Drive),
                speed_kph: Some(112.0),
                range_km: Some(470),
                ev_battery_pct: Some(73),
                fuel_pct: Some(58),
                outside_temp_c: Some(15.5),
            },
            Self::EvCharging => VehicleDataUpdate {
                parked: Some(true),
                gear: Some(Gear::Park),
                speed_kph: Some(0.0),
                range_km: Some(240),
                ev_battery_pct: Some(35),
                fuel_pct: None,
                outside_temp_c: Some(21.0),
            },
        }
    }

    /// Complete immutable snapshot for this scenario.
    pub fn data(self) -> VehicleData {
        let mut data = sanitized_update(&self.update());
        data.source = VehicleDataSource::Emulated;
        data.updated_at = Some(EMULATOR_UPDATED_AT_MS);
        data
    }
}

/// Deterministic mock vehicle-data source, opt-in via
/// `CATPLAY_VEHICLE_EMULATOR=1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VehicleDataEmulator {
    scenario: VehicleScenario,
}

impl Default for VehicleDataEmulator {
    fn default() -> Self {
        Self::new(VehicleScenario::Parked)
    }
}

impl VehicleDataEmulator {
    pub const fn new(scenario: VehicleScenario) -> Self {
        Self { scenario }
    }

    /// Returns an emulator only when `CATPLAY_VEHICLE_EMULATOR` is exactly `1`.
    pub fn from_env() -> Option<Self> {
        Self::from_env_with(|key| std::env::var(key).ok())
    }

    /// Testable env lookup variant; no process environment is mutated.
    pub fn from_env_with(lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        Self::enabled_from_lookup(&lookup).then(|| Self::new(VehicleScenario::Parked))
    }

    pub fn is_enabled_from_env() -> bool {
        Self::enabled_from_lookup(&|key| std::env::var(key).ok())
    }

    pub fn enabled_from_lookup(lookup: &impl Fn(&str) -> Option<String>) -> bool {
        lookup(EMULATOR_ENV).as_deref() == Some("1")
    }

    /// True only for the exact string `"1"`.
    pub fn enabled_from_value(value: Option<&str>) -> bool {
        value == Some("1")
    }

    pub const fn scenario(&self) -> VehicleScenario {
        self.scenario
    }

    pub fn set_scenario(&mut self, scenario: VehicleScenario) {
        self.scenario = scenario;
    }

    /// Deterministic snapshot for the current scenario.
    pub fn snapshot(&self) -> VehicleData {
        self.scenario.data()
    }

    /// Push the current scenario into `store`. Returns `false` when ignored
    /// because real car data currently owns the store.
    pub fn apply_to(&self, store: &VehicleDataStore) -> bool {
        store.apply_emulated_at(&self.scenario.update(), EMULATOR_UPDATED_AT_MS)
    }
}

/// Bound text to [`MAX_WIDGET_SUMMARY_BYTES`] on a UTF-8 character boundary.
fn truncate_bound(mut text: String) -> String {
    if text.len() <= MAX_WIDGET_SUMMARY_BYTES {
        return text;
    }
    let mut keep = MAX_WIDGET_SUMMARY_BYTES;
    while keep > 0 && !text.is_char_boundary(keep) {
        keep -= 1;
    }
    text.truncate(keep);
    text
}

/// Pure, bounded, zero-PII one-line summary for a read-only vehicle widget.
pub fn format_vehicle_widget(data: &VehicleData) -> String {
    if data.is_empty() {
        return "Vehicle data unavailable".to_string();
    }
    let mut text = String::with_capacity(MAX_WIDGET_SUMMARY_BYTES);
    let status = match data.parked {
        Some(true) => "Parked",
        Some(false) => "Driving",
        None => "Vehicle",
    };
    let _ = write!(text, "{status}");
    if let Some(speed) = data.speed_kph {
        let _ = write!(text, " {speed:.0} km/h");
    }
    if let Some(range) = data.range_km {
        let _ = write!(text, " {range} km");
    }
    if let Some(percent) = data.ev_battery_pct {
        let _ = write!(text, " EV {percent}%");
    }
    if let Some(percent) = data.fuel_pct {
        let _ = write!(text, " Fuel {percent}%");
    }
    if let Some(temp) = data.outside_temp_c {
        let _ = write!(text, " {temp:.0}C");
    }
    truncate_bound(text)
}

/// Read-only structured widget payload derived purely from [`VehicleData`].
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct VehicleWidgetSummary {
    /// Bounded one-line text, at most [`MAX_WIDGET_SUMMARY_BYTES`] UTF-8 bytes.
    pub text: String,
    pub source: VehicleDataSource,
    pub parked: Option<bool>,
    pub speed_kph: Option<f32>,
    pub range_km: Option<u32>,
    pub ev_battery_pct: Option<u8>,
    pub fuel_pct: Option<u8>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn car_update() -> VehicleDataUpdate {
        VehicleDataUpdate {
            parked: Some(false),
            gear: Some(Gear::Drive),
            speed_kph: Some(64.5),
            range_km: Some(310),
            ev_battery_pct: Some(66),
            fuel_pct: Some(40),
            outside_temp_c: Some(12.5),
        }
    }

    #[test]
    fn starts_empty_and_never_invents_fields() {
        let store = VehicleDataStore::new();
        let reader = store.reader();
        assert_eq!(reader.snapshot(), VehicleData::default());
        assert!(reader.snapshot().is_empty());
        assert_eq!(reader.snapshot().source(), VehicleDataSource::Unknown);
        assert_eq!(reader.snapshot().updated_at(), None);
        assert_eq!(reader.snapshot().is_parked(), None);
        assert_eq!(reader.snapshot().is_driving(), None);

        store.apply_car(&VehicleDataUpdate::default());
        assert!(reader.snapshot().is_empty(), "an empty delta reports nothing");
        assert!(!store.apply_emulated_at(&VehicleDataUpdate::default(), 1));
        assert!(reader.snapshot().is_empty());
    }

    #[test]
    fn applies_car_fields_and_tracks_source_and_timestamp() {
        let store = VehicleDataStore::new();
        let reader = store.reader();
        store.apply_car_at(&car_update(), 1_700_000_000_123);
        let data = reader.snapshot();

        assert!(!data.is_empty());
        assert_eq!(data.parked(), Some(false));
        assert_eq!(data.gear(), Some(Gear::Drive));
        assert_eq!(data.speed_kph(), Some(64.5));
        assert_eq!(data.range_km(), Some(310));
        assert_eq!(data.ev_battery_pct(), Some(66));
        assert_eq!(data.fuel_pct(), Some(40));
        assert_eq!(data.outside_temp_c(), Some(12.5));
        assert_eq!(data.source(), VehicleDataSource::Car);
        assert_eq!(data.updated_at(), Some(1_700_000_000_123));
        assert_eq!(data.is_parked(), Some(false));
        assert_eq!(data.is_driving(), Some(true));
    }

    #[test]
    fn speed_temperature_and_percentages_are_clamped_and_nan_safe() {
        let store = VehicleDataStore::new();
        let reader = store.reader();

        // Speed is clamped to 0..=400.
        for (reported, expected) in [
            (-50.0, 0.0),
            (0.0, 0.0),
            (48.5, 48.5),
            (MAX_SPEED_KPH, MAX_SPEED_KPH),
            (9999.0, MAX_SPEED_KPH),
        ] {
            store.apply_car_at(
                &VehicleDataUpdate { speed_kph: Some(reported), ..Default::default() },
                1,
            );
            assert_eq!(reader.snapshot().speed_kph(), Some(expected), "{reported}");
        }

        // Non-finite floats are rejected and leave the previous value untouched.
        store.apply_car_at(&VehicleDataUpdate { speed_kph: Some(42.0), ..Default::default() }, 2);
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            store.apply_car_at(&VehicleDataUpdate { speed_kph: Some(bad), ..Default::default() }, 3);
            assert_eq!(reader.snapshot().speed_kph(), Some(42.0), "{bad}");
            assert_eq!(reader.snapshot().updated_at(), Some(2), "rejected fields are ignored");
        }

        // Temperature is clamped to -60..=80 and rejects non-finite values.
        for (reported, expected) in [
            (-200.0, MIN_OUTSIDE_TEMP_C),
            (21.5, 21.5),
            (MAX_OUTSIDE_TEMP_C, MAX_OUTSIDE_TEMP_C),
            (200.0, MAX_OUTSIDE_TEMP_C),
        ] {
            store.apply_car_at(
                &VehicleDataUpdate { outside_temp_c: Some(reported), ..Default::default() },
                4,
            );
            assert_eq!(reader.snapshot().outside_temp_c(), Some(expected), "{reported}");
        }
        store.apply_car_at(&VehicleDataUpdate { outside_temp_c: Some(f32::NAN), ..Default::default() }, 5);
        assert_eq!(reader.snapshot().outside_temp_c(), Some(MAX_OUTSIDE_TEMP_C));

        // Percentages are clamped to 100.
        store.apply_car_at(
            &VehicleDataUpdate { ev_battery_pct: Some(101), fuel_pct: Some(u8::MAX), ..Default::default() },
            6,
        );
        assert_eq!(reader.snapshot().ev_battery_pct(), Some(100));
        assert_eq!(reader.snapshot().fuel_pct(), Some(100));

        store.apply_car_at(
            &VehicleDataUpdate { ev_battery_pct: Some(0), fuel_pct: Some(0), ..Default::default() },
            7,
        );
        assert_eq!(reader.snapshot().ev_battery_pct(), Some(0));
        assert_eq!(reader.snapshot().fuel_pct(), Some(0));

        // A NaN on an empty store never invents a field.
        let fresh = VehicleDataStore::new();
        let fresh_reader = fresh.reader();
        fresh.apply_car_at(
            &VehicleDataUpdate {
                speed_kph: Some(f32::NAN),
                outside_temp_c: Some(f32::NAN),
                ..Default::default()
            },
            1,
        );
        assert_eq!(fresh_reader.snapshot().speed_kph(), None);
        assert_eq!(fresh_reader.snapshot().outside_temp_c(), None);
        assert_eq!(fresh_reader.snapshot().source(), VehicleDataSource::Unknown);
    }

    #[test]
    fn car_source_always_wins_over_emulator() {
        let store = VehicleDataStore::new();
        let reader = store.reader();
        let emulator = VehicleDataEmulator::new(VehicleScenario::CityDriving);

        assert!(emulator.apply_to(&store));
        let emulated = reader.snapshot();
        assert_eq!(emulated.source(), VehicleDataSource::Emulated);
        assert_eq!(emulated.speed_kph(), Some(48.0));
        assert_eq!(emulated.parked(), Some(false));

        // First real car update replaces the emulated snapshot entirely.
        store.apply_car_at(
            &VehicleDataUpdate {
                parked: Some(true),
                gear: Some(Gear::Park),
                speed_kph: Some(0.0),
                ..Default::default()
            },
            777,
        );
        let car = reader.snapshot();
        assert_eq!(car.source(), VehicleDataSource::Car);
        assert_eq!(car.parked(), Some(true));
        assert_eq!(car.speed_kph(), Some(0.0));
        assert_eq!(car.range_km(), None, "stale emulated range must not survive");
        assert_eq!(car.ev_battery_pct(), None);
        assert_eq!(car.updated_at(), Some(777));

        // Later emulator updates are ignored while car data is held.
        for scenario in VehicleScenario::ALL {
            let emulator = VehicleDataEmulator::new(scenario);
            assert!(!emulator.apply_to(&store), "{scenario:?}");
            assert_eq!(reader.snapshot(), car);
        }
        // Empty car updates are also ignored and never let the emulator through.
        store.apply_car_at(&VehicleDataUpdate::default(), 999);
        assert_eq!(reader.snapshot(), car);

        // Once cleared, the emulator can be applied again.
        store.clear();
        assert!(emulator.apply_to(&store));
        assert_eq!(reader.snapshot().source(), VehicleDataSource::Emulated);
        assert_eq!(reader.snapshot().parked(), Some(false));
    }

    #[test]
    fn car_deltas_keep_unreported_fields() {
        let store = VehicleDataStore::new();
        let reader = store.reader();
        store.apply_car_at(&car_update(), 10);
        store.apply_car_at(
            &VehicleDataUpdate { speed_kph: Some(30.0), fuel_pct: Some(0), ..Default::default() },
            20,
        );
        let data = reader.snapshot();
        assert_eq!(data.speed_kph(), Some(30.0));
        assert_eq!(data.fuel_pct(), Some(0));
        assert_eq!(data.parked(), Some(false));
        assert_eq!(data.gear(), Some(Gear::Drive));
        assert_eq!(data.range_km(), Some(310));
        assert_eq!(data.ev_battery_pct(), Some(66));
        assert_eq!(data.outside_temp_c(), Some(12.5));
        assert_eq!(data.updated_at(), Some(20));
    }

    #[test]
    fn preset_scenarios_are_deterministic_and_distinct() {
        let parked = VehicleScenario::Parked.data();
        let city = VehicleScenario::CityDriving.data();
        let highway = VehicleScenario::Highway.data();
        let charging = VehicleScenario::EvCharging.data();

        for data in [parked, city, highway, charging] {
            assert_eq!(data.source(), VehicleDataSource::Emulated);
            assert_eq!(data.updated_at(), Some(EMULATOR_UPDATED_AT_MS));
            assert_eq!(data, data);
            assert!(data.is_parked().is_some());
            assert!(data.speed_kph().unwrap() >= MIN_SPEED_KPH);
            assert!(data.speed_kph().unwrap() <= MAX_SPEED_KPH);
            assert!(data.ev_battery_pct().unwrap() <= MAX_PERCENT);
            if let Some(fuel) = data.fuel_pct() {
                assert!(fuel <= MAX_PERCENT);
            }
            assert!(data.outside_temp_c().unwrap() >= MIN_OUTSIDE_TEMP_C);
            assert!(data.outside_temp_c().unwrap() <= MAX_OUTSIDE_TEMP_C);
        }

        // Gating semantics for tests.
        assert_eq!(parked.is_parked(), Some(true));
        assert_eq!(parked.is_driving(), Some(false));
        assert_eq!(parked.gear(), Some(Gear::Park));
        assert_eq!(parked.speed_kph(), Some(0.0));
        assert_eq!(city.is_parked(), Some(false));
        assert_eq!(city.is_driving(), Some(true));
        assert_eq!(city.gear(), Some(Gear::Drive));
        assert_eq!(highway.is_driving(), Some(true));
        assert!(highway.speed_kph().unwrap() > city.speed_kph().unwrap());
        assert_eq!(charging.is_parked(), Some(true));
        assert_eq!(charging.fuel_pct(), None, "EV charging preset has no fuel");
        assert!(charging.ev_battery_pct().unwrap() < city.ev_battery_pct().unwrap());

        // Deterministic: repeated snapshot and store application are identical.
        let emulator = VehicleDataEmulator::new(VehicleScenario::Highway);
        assert_eq!(emulator.snapshot(), emulator.snapshot());
        let store = VehicleDataStore::new();
        assert!(emulator.apply_to(&store));
        assert_eq!(store.reader().snapshot(), highway);
    }

    #[test]
    fn emulator_is_opt_in_and_scenarios_parse() {
        assert_eq!(EMULATOR_ENV, "CATPLAY_VEHICLE_EMULATOR");
        for value in [None, Some(""), Some("0"), Some("true"), Some("yes"), Some("2"), Some(" 1")] {
            assert!(!VehicleDataEmulator::enabled_from_value(value), "{value:?}");
            let lookup = |_: &str| value.map(str::to_owned);
            assert!(!VehicleDataEmulator::enabled_from_lookup(&lookup), "{value:?}");
            assert!(VehicleDataEmulator::from_env_with(lookup).is_none(), "{value:?}");
        }
        assert!(VehicleDataEmulator::enabled_from_value(Some("1")));
        let enabled = VehicleDataEmulator::from_env_with(|key| {
            (key == EMULATOR_ENV).then(|| "1".to_string())
        })
        .expect("explicit opt-in enables emulator");
        assert_eq!(enabled.scenario(), VehicleScenario::Parked);

        for scenario in VehicleScenario::ALL {
            assert_eq!(VehicleScenario::parse(scenario.as_str()), Some(scenario));
            assert_eq!(VehicleScenario::parse(&format!("{scenario:?}")), Some(scenario));
        }
        assert_eq!(VehicleScenario::parse("city-driving"), Some(VehicleScenario::CityDriving));
        assert_eq!(VehicleScenario::parse("EV CHARGING"), Some(VehicleScenario::EvCharging));
        assert_eq!(VehicleScenario::parse("nope"), None);
    }

    #[test]
    fn readers_share_state_and_clear_reset_and_drop_discard_everything() {
        let store = VehicleDataStore::new();
        let reader = store.reader();
        let second = reader.clone();
        store.apply_car_at(&car_update(), 42);
        assert_eq!(reader.snapshot(), second.snapshot());
        assert_eq!(second.snapshot().speed_kph(), Some(64.5));

        store.clear();
        assert!(reader.snapshot().is_empty());
        assert!(second.snapshot().is_empty());
        assert_eq!(reader.snapshot().source(), VehicleDataSource::Unknown);

        store.apply_car_at(&car_update(), 43);
        assert_eq!(reader.snapshot().speed_kph(), Some(64.5));
        store.reset();
        assert!(reader.snapshot().is_empty());
        assert!(second.snapshot().is_empty());

        let emulator = VehicleDataEmulator::new(VehicleScenario::Parked);
        assert!(emulator.apply_to(&store));
        assert_eq!(reader.snapshot().parked(), Some(true));
        drop(store);
        assert_eq!(reader.snapshot(), VehicleData::default());
        assert_eq!(second.snapshot(), VehicleData::default());
    }

    #[test]
    fn serialization_and_debug_contain_no_pii_and_stay_bounded() {
        let store = VehicleDataStore::new();
        store.apply_car_at(&car_update(), 1_700_000_000_000);
        let data = store.reader().snapshot();

        let json = data.to_json().expect("serialize");
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        let object = value.as_object().expect("object");
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "ev_battery_pct",
                "fuel_pct",
                "gear",
                "outside_temp_c",
                "parked",
                "range_km",
                "source",
                "speed_kph",
                "updated_at",
            ]
        );
        // Every value is a scalar; there is nowhere for a VIN, plate or owner.
        assert!(object.values().all(|v| v.is_boolean() || v.is_number() || v.is_string() || v.is_null()));
        assert!(object.values().all(|v| !v.is_array() && !v.is_object()));
        let lower = json.to_ascii_lowercase();
        for forbidden in ["vin", "plate", "owner", "driver", "address", "email", "phone"] {
            assert!(!lower.contains(forbidden), "unexpected {forbidden} in {json}");
        }
        assert!(json.len() < 512, "bounded serialization: {}", json.len());

        let debug = format!("{data:?}");
        let lower_debug = debug.to_ascii_lowercase();
        for forbidden in ["vin", "plate", "owner", "driver", "address", "email", "phone"] {
            assert!(!lower_debug.contains(forbidden), "unexpected {forbidden} in {debug}");
        }
        assert!(debug.len() < 512);
    }

    #[test]
    fn widget_summary_is_pure_bounded_and_uses_only_vehicle_fields() {
        let empty = VehicleData::default();
        let summary = empty.widget_summary();
        assert_eq!(summary.text, "Vehicle data unavailable");
        assert_eq!(summary.source, VehicleDataSource::Unknown);
        assert!(summary.parked.is_none());
        assert!(summary.text.len() <= MAX_WIDGET_SUMMARY_BYTES);

        let parked = VehicleScenario::Parked.data().widget_summary();
        assert_eq!(
            parked.text,
            "Parked 0 km/h 520 km EV 82% Fuel 64% 18C"
        );
        assert_eq!(parked.source, VehicleDataSource::Emulated);
        assert_eq!(parked.parked, Some(true));
        assert_eq!(parked.speed_kph, Some(0.0));
        assert_eq!(parked.range_km, Some(520));
        assert_eq!(parked.ev_battery_pct, Some(82));
        assert_eq!(parked.fuel_pct, Some(64));

        let city = VehicleScenario::CityDriving.data().widget_summary();
        assert!(city.text.starts_with("Driving 48 km/h"), "{}", city.text);
        let highway = VehicleScenario::Highway.data().widget_summary();
        assert!(highway.text.starts_with("Driving 112 km/h"), "{}", highway.text);

        // Extreme but valid values still fit the bound.
        let store = VehicleDataStore::new();
        store.apply_car_at(
            &VehicleDataUpdate {
                parked: Some(false),
                gear: Some(Gear::Sport),
                speed_kph: Some(f32::MAX),
                range_km: Some(u32::MAX),
                ev_battery_pct: Some(u8::MAX),
                fuel_pct: Some(u8::MAX),
                outside_temp_c: Some(f32::MAX),
            },
            1,
        );
        let extreme = store.reader().snapshot().widget_summary();
        assert!(extreme.text.len() <= MAX_WIDGET_SUMMARY_BYTES, "{}", extreme.text);
        assert!(extreme.text.starts_with("Driving 400 km/h"));
        assert!(extreme.text.is_ascii());
        assert_eq!(extreme, store.reader().snapshot().widget_summary());
    }
}
