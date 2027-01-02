//! Bounded in-memory power status taken from iAP2 `PowerUpdate` (0xAE01).
//!
//! One [`PowerStatusStore`] is owned by whoever reads the phone's iAP2 session and
//! hands out cloneable [`PowerStatusReader`]s for the UI and diagnostics. Updates are
//! deltas: an absent field leaves the previously reported value untouched. Every
//! field is a fixed-size scalar, the battery percentage is clamped to 0..=100, and
//! dropping or clearing the store discards everything for all readers.
//!
//! Nothing here is persisted or logged, and the store holds no identifiers.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use catplay_csm::msg::{AccessoryPowerModes, BatteryChargingState, PowerUpdate};
use serde::Serialize;

use crate::fingerprint::Fingerprint;

/// Upper bound of the reported battery percentage.
pub const MAX_BATTERY_PERCENT: u8 = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChargingState {
    Disabled,
    Charging,
    Charged,
}

impl From<BatteryChargingState> for ChargingState {
    fn from(state: BatteryChargingState) -> Self {
        match state {
            BatteryChargingState::Disabled => Self::Disabled,
            BatteryChargingState::Charging => Self::Charging,
            BatteryChargingState::Charged => Self::Charged,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessoryPowerMode {
    Reserved,
    LowPower,
    IntermittentHighPower,
    UltraHighPower,
}

impl From<AccessoryPowerModes> for AccessoryPowerMode {
    fn from(mode: AccessoryPowerModes) -> Self {
        match mode {
            AccessoryPowerModes::Reserved => Self::Reserved,
            AccessoryPowerModes::LowPower => Self::LowPower,
            AccessoryPowerModes::IntermittentHighPower => Self::IntermittentHighPower,
            AccessoryPowerModes::UltraHighPower => Self::UltraHighPower,
        }
    }
}

/// Immutable copy of the last reported power fields.
///
/// `None` means the phone has not reported that field yet. The default value is
/// therefore completely empty.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PowerStatusSnapshot {
    battery_percent: Option<u8>,
    charging_state: Option<ChargingState>,
    external_charger_connected: Option<bool>,
    battery_will_charge_if_power_is_present: Option<bool>,
    accessory_power_mode: Option<AccessoryPowerMode>,
    charger_voltage: Option<u16>,
    charger_current: Option<u16>,
    maximum_current_drawn_from_accessory: Option<u16>,
    maximum_current_drawn_from_device: Option<u16>,
    available_siphoning_current: Option<u16>,
    reserve_current: Option<u16>,
    min_siphoning_current: Option<u16>,
    max_non_siphoning_current: Option<u16>,
}

impl PowerStatusSnapshot {
    /// Battery charge level, clamped to 0..=100.
    pub fn battery_percent(&self) -> Option<u8> {
        self.battery_percent
    }

    pub fn charging_state(&self) -> Option<ChargingState> {
        self.charging_state
    }

    /// Whether an external charger is connected, as reported by the phone.
    pub fn external_charger_connected(&self) -> Option<bool> {
        self.external_charger_connected
    }

    pub fn battery_will_charge_if_power_is_present(&self) -> Option<bool> {
        self.battery_will_charge_if_power_is_present
    }

    pub fn accessory_power_mode(&self) -> Option<AccessoryPowerMode> {
        self.accessory_power_mode
    }

    /// Charger voltage, clamped to the wire type's range (`u16`).
    pub fn charger_voltage(&self) -> Option<u16> {
        self.charger_voltage
    }

    /// Charger current, clamped to the wire type's range (`u16`).
    pub fn charger_current(&self) -> Option<u16> {
        self.charger_current
    }

    /// Maximum current the phone will draw from the accessory.
    pub fn maximum_current_drawn_from_accessory(&self) -> Option<u16> {
        self.maximum_current_drawn_from_accessory
    }

    /// Maximum current the accessory may draw from the phone.
    pub fn maximum_current_drawn_from_device(&self) -> Option<u16> {
        self.maximum_current_drawn_from_device
    }

    pub fn available_siphoning_current(&self) -> Option<u16> {
        self.available_siphoning_current
    }

    pub fn reserve_current(&self) -> Option<u16> {
        self.reserve_current
    }

    pub fn min_siphoning_current(&self) -> Option<u16> {
        self.min_siphoning_current
    }

    pub fn max_non_siphoning_current(&self) -> Option<u16> {
        self.max_non_siphoning_current
    }

    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Lightweight change fingerprint covering every scalar power field.
    pub fn fingerprint(&self) -> u64 {
        let mut fp = Fingerprint::new();
        fp.option(self.battery_percent, |fp, value| fp.u8(value));
        fp.option(self.charging_state.map(charging_state_code), |fp, value| fp.u8(value));
        fp.option(self.external_charger_connected, |fp, value| fp.bool(value));
        fp.option(self.battery_will_charge_if_power_is_present, |fp, value| fp.bool(value));
        fp.option(self.accessory_power_mode.map(accessory_power_mode_code), |fp, value| fp.u8(value));
        fp.option(self.charger_voltage, |fp, value| fp.u16(value));
        fp.option(self.charger_current, |fp, value| fp.u16(value));
        fp.option(self.maximum_current_drawn_from_accessory, |fp, value| fp.u16(value));
        fp.option(self.maximum_current_drawn_from_device, |fp, value| fp.u16(value));
        fp.option(self.available_siphoning_current, |fp, value| fp.u16(value));
        fp.option(self.reserve_current, |fp, value| fp.u16(value));
        fp.option(self.min_siphoning_current, |fp, value| fp.u16(value));
        fp.option(self.max_non_siphoning_current, |fp, value| fp.u16(value));
        fp.finish()
    }
}

fn charging_state_code(state: ChargingState) -> u8 {
    match state {
        ChargingState::Disabled => 0,
        ChargingState::Charging => 1,
        ChargingState::Charged => 2,
    }
}

fn accessory_power_mode_code(mode: AccessoryPowerMode) -> u8 {
    match mode {
        AccessoryPowerMode::Reserved => 0,
        AccessoryPowerMode::LowPower => 1,
        AccessoryPowerMode::IntermittentHighPower => 2,
        AccessoryPowerMode::UltraHighPower => 3,
    }
}

fn lock(state: &Mutex<PowerStatusSnapshot>) -> MutexGuard<'_, PowerStatusSnapshot> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Write side. Not cloneable, so there is a single producer.
#[derive(Default)]
pub struct PowerStatusStore {
    state: Arc<Mutex<PowerStatusSnapshot>>,
}

impl PowerStatusStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reader(&self) -> PowerStatusReader {
        PowerStatusReader { state: self.state.clone() }
    }

    /// Applies an iAP2 delta. Fields absent from the update stay unchanged.
    pub fn apply(&self, update: &PowerUpdate) {
        let mut snapshot = lock(&self.state);
        if let Some(level) = update.battery_charge_level {
            snapshot.battery_percent = Some(level.min(u16::from(MAX_BATTERY_PERCENT)) as u8);
        }
        if let Some(state) = update.battery_charging_state {
            snapshot.charging_state = Some(state.into());
        }
        if let Some(connected) = update.is_external_charger_connected {
            snapshot.external_charger_connected = Some(connected);
        }
        if let Some(will_charge) = update.device_battery_will_charge_if_power_is_present {
            snapshot.battery_will_charge_if_power_is_present = Some(will_charge);
        }
        if let Some(mode) = update.accessory_power_mode {
            snapshot.accessory_power_mode = Some(mode.into());
        }
        if let Some(value) = update.charger_voltage {
            snapshot.charger_voltage = Some(value);
        }
        if let Some(value) = update.charger_current {
            snapshot.charger_current = Some(value);
        }
        if let Some(value) = update.maximum_current_drawn_from_accessory {
            snapshot.maximum_current_drawn_from_accessory = Some(value);
        }
        if let Some(value) = update.maximum_current_drawn_from_device {
            snapshot.maximum_current_drawn_from_device = Some(value);
        }
        if let Some(value) = update.available_siphoning_current {
            snapshot.available_siphoning_current = Some(value);
        }
        if let Some(value) = update.reserve_current {
            snapshot.reserve_current = Some(value);
        }
        if let Some(value) = update.min_siphoning_current {
            snapshot.min_siphoning_current = Some(value);
        }
        if let Some(value) = update.max_non_siphoning_current {
            snapshot.max_non_siphoning_current = Some(value);
        }
    }

    /// Phone disconnected; discard everything, including the original report.
    pub fn clear(&self) {
        *lock(&self.state) = PowerStatusSnapshot::default();
    }
}

/// A dropped producer can never report a disconnect, so its data goes with it.
impl Drop for PowerStatusStore {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Read side, cheap to clone and safe to share between threads.
#[derive(Clone)]
pub struct PowerStatusReader {
    state: Arc<Mutex<PowerStatusSnapshot>>,
}

impl PowerStatusReader {
    pub fn snapshot(&self) -> PowerStatusSnapshot {
        *lock(&self.state)
    }

    /// Lightweight change fingerprint; nothing is allocated.
    pub fn fingerprint(&self) -> u64 {
        lock(&self.state).fingerprint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full_update() -> PowerUpdate {
        PowerUpdate {
            maximum_current_drawn_from_accessory: Some(1_500),
            device_battery_will_charge_if_power_is_present: Some(true),
            accessory_power_mode: Some(AccessoryPowerModes::UltraHighPower),
            available_siphoning_current: Some(500),
            is_external_charger_connected: Some(true),
            battery_charging_state: Some(BatteryChargingState::Charging),
            battery_charge_level: Some(87),
            maximum_current_drawn_from_device: Some(300),
            charger_current: Some(1_200),
            charger_voltage: Some(5_000),
            reserve_current: Some(100),
            min_siphoning_current: Some(250),
            max_non_siphoning_current: Some(2_000),
        }
    }

    #[test]
    fn starts_empty_and_never_invents_fields() {
        let store = PowerStatusStore::new();
        let reader = store.reader();
        assert_eq!(reader.snapshot(), PowerStatusSnapshot::default());
        assert!(reader.snapshot().is_empty());

        store.apply(&PowerUpdate::default());
        assert!(reader.snapshot().is_empty(), "an empty delta reports nothing");
    }

    #[test]
    fn applies_all_fields_from_an_update() {
        let store = PowerStatusStore::new();
        let reader = store.reader();
        store.apply(&full_update());
        let s = reader.snapshot();

        assert!(!s.is_empty());
        assert_eq!(s.battery_percent(), Some(87));
        assert_eq!(s.charging_state(), Some(ChargingState::Charging));
        assert_eq!(s.external_charger_connected(), Some(true));
        assert_eq!(s.battery_will_charge_if_power_is_present(), Some(true));
        assert_eq!(s.accessory_power_mode(), Some(AccessoryPowerMode::UltraHighPower));
        assert_eq!(s.charger_voltage(), Some(5_000));
        assert_eq!(s.charger_current(), Some(1_200));
        assert_eq!(s.maximum_current_drawn_from_accessory(), Some(1_500));
        assert_eq!(s.maximum_current_drawn_from_device(), Some(300));
        assert_eq!(s.available_siphoning_current(), Some(500));
        assert_eq!(s.reserve_current(), Some(100));
        assert_eq!(s.min_siphoning_current(), Some(250));
        assert_eq!(s.max_non_siphoning_current(), Some(2_000));
    }

    #[test]
    fn battery_percentage_is_clamped() {
        let store = PowerStatusStore::new();
        let reader = store.reader();
        for (reported, expected) in [(0, 0), (1, 1), (50, 50), (100, 100), (101, 100), (u16::MAX, 100)] {
            store.apply(&PowerUpdate {
                battery_charge_level: Some(reported),
                ..Default::default()
            });
            assert_eq!(reader.snapshot().battery_percent(), Some(expected), "{reported}");
        }
    }

    #[test]
    fn maps_charging_states_and_power_modes() {
        let store = PowerStatusStore::new();
        let reader = store.reader();
        for (raw, expected) in [
            (BatteryChargingState::Disabled, ChargingState::Disabled),
            (BatteryChargingState::Charging, ChargingState::Charging),
            (BatteryChargingState::Charged, ChargingState::Charged),
        ] {
            store.apply(&PowerUpdate {
                battery_charging_state: Some(raw),
                ..Default::default()
            });
            assert_eq!(reader.snapshot().charging_state(), Some(expected));
        }
        for (raw, expected) in [
            (AccessoryPowerModes::Reserved, AccessoryPowerMode::Reserved),
            (AccessoryPowerModes::LowPower, AccessoryPowerMode::LowPower),
            (
                AccessoryPowerModes::IntermittentHighPower,
                AccessoryPowerMode::IntermittentHighPower,
            ),
            (AccessoryPowerModes::UltraHighPower, AccessoryPowerMode::UltraHighPower),
        ] {
            store.apply(&PowerUpdate {
                accessory_power_mode: Some(raw),
                ..Default::default()
            });
            assert_eq!(reader.snapshot().accessory_power_mode(), Some(expected));
        }
    }

    #[test]
    fn deltas_keep_unreported_fields_and_falsy_values_take_effect() {
        let store = PowerStatusStore::new();
        let reader = store.reader();
        store.apply(&full_update());

        store.apply(&PowerUpdate {
            battery_charge_level: Some(10),
            is_external_charger_connected: Some(false),
            ..Default::default()
        });
        let s = reader.snapshot();
        assert_eq!(s.battery_percent(), Some(10));
        assert_eq!(s.external_charger_connected(), Some(false));
        assert_eq!(s.charging_state(), Some(ChargingState::Charging));
        assert_eq!(s.charger_voltage(), Some(5_000));
        assert_eq!(s.charger_current(), Some(1_200));
        assert_eq!(s.maximum_current_drawn_from_accessory(), Some(1_500));

        store.apply(&PowerUpdate {
            charger_current: Some(0),
            maximum_current_drawn_from_device: Some(0),
            ..Default::default()
        });
        let s = reader.snapshot();
        assert_eq!(s.charger_current(), Some(0));
        assert_eq!(s.maximum_current_drawn_from_device(), Some(0));
        assert_eq!(s.charger_voltage(), Some(5_000));

        let before = reader.snapshot();
        store.apply(&PowerUpdate::default());
        assert_eq!(reader.snapshot(), before);
    }

    #[test]
    fn readers_share_state_and_clearing_discards_everything() {
        let store = PowerStatusStore::new();
        let reader = store.reader();
        let second = reader.clone();
        store.apply(&full_update());
        assert_eq!(reader.snapshot(), second.snapshot());
        assert_eq!(second.snapshot().battery_percent(), Some(87));

        store.clear();
        assert!(reader.snapshot().is_empty());
        assert!(second.snapshot().is_empty());

        store.apply(&PowerUpdate {
            battery_charge_level: Some(55),
            ..Default::default()
        });
        assert_eq!(reader.snapshot().battery_percent(), Some(55));
        drop(store);
        assert_eq!(reader.snapshot(), PowerStatusSnapshot::default());
        assert_eq!(second.snapshot(), PowerStatusSnapshot::default());
    }
}
