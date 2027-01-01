//! Bounded in-memory clock taken from iAP2 `DeviceTimeUpdate`.
//!
//! One [`DeviceTimeStore`] is owned by whoever reads the phone's iAP2 session and hands out cloneable
//! [`DeviceTimeReader`]s. The time advances with the monotonic clock from the moment it was received, so
//! it does not depend on an RTC. Dropping the store (phone disconnected) clears it. Nothing here touches
//! the system clock.
//!
//! `seconds_since_reference_date` is read as Unix time, as the packet definition in `catplay_csm`
//! documents (reference date Jan 1, 1970 GMT). This is not yet verified against an iPhone. Values outside
//! [`MIN_UNIX_SECONDS`]..[`MAX_UNIX_SECONDS`] are rejected, so a phone counting from Apple's 2001
//! reference date would leave the clock unknown rather than set it 31 years back.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use catplay_csm::msg::DeviceTimeUpdate;

/// 2020-01-01T00:00:00Z.
pub const MIN_UNIX_SECONDS: u64 = 1_577_836_800;
/// 2100-01-01T00:00:00Z, exclusive.
pub const MAX_UNIX_SECONDS: u64 = 4_102_444_800;
pub const MAX_TIME_ZONE_OFFSET_MINUTES: i16 = 14 * 60;
pub const MAX_DAYLIGHT_SAVINGS_OFFSET_MINUTES: i8 = 120;

#[derive(Clone, Copy)]
struct Sample {
    utc: SystemTime,
    time_zone_offset_minutes: i16,
    daylight_savings_offset_minutes: i8,
    received_at: Instant,
}

/// The clock as of the moment it was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceTimeSnapshot {
    pub utc: SystemTime,
    /// Time zone offset from GMT, clamped to ±14 h.
    pub time_zone_offset_minutes: i16,
    /// Daylight savings offset, clamped to ±2 h.
    pub daylight_savings_offset_minutes: i8,
}

impl DeviceTimeSnapshot {
    /// Time zone plus daylight savings offset.
    pub fn utc_offset_minutes(&self) -> i16 {
        self.time_zone_offset_minutes + i16::from(self.daylight_savings_offset_minutes)
    }

    /// Local wall-clock time: [`Self::utc`] shifted by [`Self::utc_offset_minutes`]. For display only.
    pub fn local(&self) -> SystemTime {
        let minutes = self.utc_offset_minutes();
        let shift = Duration::from_secs(u64::from(minutes.unsigned_abs()) * 60);
        if minutes < 0 { self.utc - shift } else { self.utc + shift }
    }
}

type State = Mutex<Option<Sample>>;

fn lock(state: &State) -> MutexGuard<'_, Option<Sample>> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

fn snapshot_at(state: &State, now: Instant) -> Option<DeviceTimeSnapshot> {
    let sample = (*lock(state))?;
    Some(DeviceTimeSnapshot {
        utc: sample.utc + now.saturating_duration_since(sample.received_at),
        time_zone_offset_minutes: sample.time_zone_offset_minutes,
        daylight_savings_offset_minutes: sample.daylight_savings_offset_minutes,
    })
}

/// Write side. Not cloneable, so there is a single producer.
#[derive(Default)]
pub struct DeviceTimeStore {
    state: Arc<State>,
}

impl DeviceTimeStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reader(&self) -> DeviceTimeReader {
        DeviceTimeReader { state: self.state.clone() }
    }

    /// Returns the accepted time, or `None` (keeping the held time) if the timestamp is implausible.
    pub fn apply(&self, update: &DeviceTimeUpdate) -> Option<DeviceTimeSnapshot> {
        self.apply_at(update, Instant::now())
    }

    fn apply_at(&self, update: &DeviceTimeUpdate, now: Instant) -> Option<DeviceTimeSnapshot> {
        let seconds = update.seconds_since_reference_date;
        if !(MIN_UNIX_SECONDS..MAX_UNIX_SECONDS).contains(&seconds) {
            return None;
        }
        *lock(&self.state) = Some(Sample {
            utc: UNIX_EPOCH + Duration::from_secs(seconds),
            time_zone_offset_minutes: update
                .time_zone_offset_minutes
                .clamp(-MAX_TIME_ZONE_OFFSET_MINUTES, MAX_TIME_ZONE_OFFSET_MINUTES),
            daylight_savings_offset_minutes: update
                .daylight_savings_offset_minutes
                .clamp(-MAX_DAYLIGHT_SAVINGS_OFFSET_MINUTES, MAX_DAYLIGHT_SAVINGS_OFFSET_MINUTES),
            received_at: now,
        });
        snapshot_at(&self.state, now)
    }
}

impl Drop for DeviceTimeStore {
    fn drop(&mut self) {
        *lock(&self.state) = None;
    }
}

#[derive(Clone)]
pub struct DeviceTimeReader {
    state: Arc<State>,
}

impl DeviceTimeReader {
    pub fn snapshot(&self) -> Option<DeviceTimeSnapshot> {
        snapshot_at(&self.state, Instant::now())
    }

    pub fn now_utc(&self) -> Option<SystemTime> {
        self.snapshot().map(|snapshot| snapshot.utc)
    }

    pub fn now_local(&self) -> Option<SystemTime> {
        self.snapshot().map(|snapshot| snapshot.local())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: u64 = 1_767_225_600; // 2026-01-01T00:00:00Z

    fn update(seconds: u64, time_zone: i16, daylight: i8) -> DeviceTimeUpdate {
        DeviceTimeUpdate {
            seconds_since_reference_date: seconds,
            time_zone_offset_minutes: time_zone,
            daylight_savings_offset_minutes: daylight,
        }
    }

    fn unix(seconds: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(seconds)
    }

    #[test]
    fn reads_the_timestamp_as_unix_time_and_rejects_implausible_values() {
        let store = DeviceTimeStore::new();
        let now = Instant::now();
        assert_eq!(snapshot_at(&store.state, now), None, "nothing is invented");
        assert_eq!(store.apply_at(&update(T, 0, 0), now).unwrap().utc, unix(T));

        // 2026-01-01 counted from 2001-01-01 looks like 1994 as Unix time.
        let apple = T - 978_307_200;
        for seconds in [0, apple, MIN_UNIX_SECONDS - 1, MAX_UNIX_SECONDS, u64::MAX] {
            assert_eq!(store.apply_at(&update(seconds, 0, 0), now), None);
        }
        assert_eq!(snapshot_at(&store.state, now).unwrap().utc, unix(T), "the held time survives");
        assert!(
            store
                .apply_at(&update(MIN_UNIX_SECONDS, 0, 0), now)
                .is_some()
        );
    }

    #[test]
    fn local_time_adds_time_zone_and_daylight_offsets() {
        let store = DeviceTimeStore::new();
        let now = Instant::now();
        let east = store.apply_at(&update(T, 60, 60), now).unwrap();
        assert_eq!(east.utc_offset_minutes(), 120);
        assert_eq!(east.local(), unix(T + 7200));
        let west = store.apply_at(&update(T, -300, 60), now).unwrap();
        assert_eq!(west.local(), unix(T - 4 * 3600));
    }

    #[test]
    fn offsets_are_clamped() {
        let store = DeviceTimeStore::new();
        let now = Instant::now();
        let high = store.apply_at(&update(T, i16::MAX, i8::MAX), now).unwrap();
        assert_eq!((high.time_zone_offset_minutes, high.daylight_savings_offset_minutes), (840, 120));
        let low = store.apply_at(&update(T, i16::MIN, i8::MIN), now).unwrap();
        assert_eq!((low.time_zone_offset_minutes, low.daylight_savings_offset_minutes), (-840, -120));
    }

    #[test]
    fn advances_with_the_monotonic_clock() {
        let store = DeviceTimeStore::new();
        let now = Instant::now();
        store.apply_at(&update(T, 0, 0), now);
        let later = snapshot_at(&store.state, now + Duration::from_secs(3600)).unwrap();
        assert_eq!(later.utc, unix(T + 3600));
    }

    #[test]
    fn dropping_the_store_clears_its_readers() {
        let store = DeviceTimeStore::new();
        let reader = store.reader();
        store.apply(&update(T, 0, 0));
        assert!(reader.now_utc().is_some() && reader.now_local().is_some());
        drop(store);
        assert_eq!(reader.snapshot(), None);
    }
}
