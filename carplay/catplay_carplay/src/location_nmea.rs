//! Passive, bounded NMEA 0183 parser/store for car->phone `LocationInformation` (0xFFFB).
//!
//! An accessory may send NMEA sentences in iAP2 `LocationInformation` messages without the phone
//! ever requesting a route. This module parses the position, speed and heading sentences that are
//! useful locally, verifies their checksums and range-checks every value before keeping it. The
//! parser is pure and has a hard input bound, so malformed or pathological strings are cheaply
//! ignored.
//!
//! One [`NmeaStore`] is owned by the iAP2 session and hands out cloneable [`NmeaReader`]s.
//! Precise coordinates never appear in `Debug` output (they are printed as `<redacted>`), and
//! dropping the store (phone disconnected) or calling [`NmeaStore::clear`] erases the held fix.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Hard upper bound on a single accepted sentence, including optional trailing CR/LF.
/// NMEA 0183 limits a sentence to 82 bytes; the extra room tolerates slightly longer
/// non-standard sentences while keeping parsing strictly bounded.
pub const MAX_SENTENCE_BYTES: usize = 96;

/// Maximum number of comma-separated fields in an accepted sentence.
const MAX_FIELDS: usize = 24;

const KNOTS_TO_MPS: f64 = 1852.0 / 3600.0;

/// UTC calendar date decoded from an RMC sentence's `ddmmyy` field (2000-2099).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UtcDate {
    pub year: u16,
    pub month: u8,
    pub day: u8,
}

/// Latest values parsed from accepted NMEA sentences.
///
/// Sentences arrive independently (and may be interleaved), so each field is `None` until a
/// sentence that carries it has been accepted. Coordinates are degrees; positive is north/east.
#[derive(Clone, Copy, Default, PartialEq)]
pub struct LocationFix {
    pub lat_deg: Option<f64>,
    pub lon_deg: Option<f64>,
    pub speed_mps: Option<f64>,
    pub heading_deg: Option<f64>,
    pub altitude_m: Option<f64>,
    pub fix_quality: Option<u8>,
    pub satellites: Option<u8>,
    pub utc_seconds_of_day: Option<f64>,
    pub utc_date: Option<UtcDate>,
}

impl LocationFix {
    fn merge(&mut self, update: LocationFix) {
        if update.lat_deg.is_some() {
            self.lat_deg = update.lat_deg;
        }
        if update.lon_deg.is_some() {
            self.lon_deg = update.lon_deg;
        }
        if update.speed_mps.is_some() {
            self.speed_mps = update.speed_mps;
        }
        if update.heading_deg.is_some() {
            self.heading_deg = update.heading_deg;
        }
        if update.altitude_m.is_some() {
            self.altitude_m = update.altitude_m;
        }
        if update.fix_quality.is_some() {
            self.fix_quality = update.fix_quality;
        }
        if update.satellites.is_some() {
            self.satellites = update.satellites;
        }
        if update.utc_seconds_of_day.is_some() {
            self.utc_seconds_of_day = update.utc_seconds_of_day;
        }
        if update.utc_date.is_some() {
            self.utc_date = update.utc_date;
        }
    }
}

fn redacted_coord(value: Option<f64>) -> Option<&'static str> {
    value.map(|_| "<redacted>")
}

impl fmt::Debug for LocationFix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocationFix")
            .field("lat_deg", &redacted_coord(self.lat_deg))
            .field("lon_deg", &redacted_coord(self.lon_deg))
            .field("speed_mps", &self.speed_mps)
            .field("heading_deg", &self.heading_deg)
            .field("altitude_m", &self.altitude_m)
            .field("fix_quality", &self.fix_quality)
            .field("satellites", &self.satellites)
            .field("utc_seconds_of_day", &self.utc_seconds_of_day)
            .field("utc_date", &self.utc_date)
            .finish()
    }
}

/// Parse one NMEA sentence into the fields it carries.
///
/// Only `$GPGGA`/`$GNGGA`, `$GPRMC`/`$GNRMC` and `$GPHDT`/`$GNHDT` are accepted. The sentence
/// must start with `$`, end with `*XX` (two hex digits, XOR of every byte between `$` and `*`),
/// fit within [`MAX_SENTENCE_BYTES`] and have sane field values. Anything else returns `None`
/// and must not modify stored state.
pub fn parse_sentence(line: &str) -> Option<LocationFix> {
    let line = line.trim_end_matches(['\r', '\n']);
    if line.is_empty() || line.len() > MAX_SENTENCE_BYTES {
        return None;
    }

    let body = line.strip_prefix('$')?;
    let star = body.find('*')?;
    let (payload, checksum_part) = body.split_at(star);
    let checksum_hex = &checksum_part[1..];
    if checksum_hex.len() != 2 || !checksum_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let expected = u8::from_str_radix(checksum_hex, 16).ok()?;
    if payload.bytes().any(|b| !(0x20..=0x7e).contains(&b)) {
        return None;
    }
    let actual = payload.bytes().fold(0u8, |acc, b| acc ^ b);
    if actual != expected {
        return None;
    }

    let mut fields = [None::<&str>; MAX_FIELDS];
    let mut count = 0;
    for (index, field) in payload.split(',').enumerate() {
        if index >= MAX_FIELDS {
            return None;
        }
        fields[index] = Some(field);
        count = index + 1;
    }
    let field = |index: usize| -> Option<&str> {
        if index < count {
            fields[index]
        } else {
            None
        }
    };

    match field(0)? {
        "GPGGA" | "GNGGA" => parse_gga(&field),
        "GPRMC" | "GNRMC" => parse_rmc(&field),
        "GPHDT" | "GNHDT" => parse_hdt(&field),
        _ => None,
    }
}

/// Returns `true` when `line` is a checksum-valid `GPGGA`/`GNGGA` with fix quality `0` or a
/// checksum-valid `GPRMC`/`GNRMC` with status `V`. Those sentences carry no fix, so a consumer
/// holding an earlier fix must clear it instead of letting a stale position survive.
pub fn sentence_reports_no_fix(line: &str) -> bool {
    let line = line.trim_end_matches(['\r', '\n']);
    if line.is_empty() || line.len() > MAX_SENTENCE_BYTES {
        return false;
    }
    let Some(body) = line.strip_prefix('$') else {
        return false;
    };
    let Some(star) = body.find('*') else {
        return false;
    };
    let (payload, checksum_part) = body.split_at(star);
    let checksum_hex = &checksum_part[1..];
    if checksum_hex.len() != 2 || !checksum_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let Some(expected) = u8::from_str_radix(checksum_hex, 16).ok() else {
        return false;
    };
    if payload.bytes().any(|b| !(0x20..=0x7e).contains(&b)) {
        return false;
    }
    if payload.bytes().fold(0u8, |acc, b| acc ^ b) != expected {
        return false;
    }
    let mut fields = payload.split(',');
    match fields.next() {
        Some("GPGGA" | "GNGGA") => fields.nth(5) == Some("0"),
        Some("GPRMC" | "GNRMC") => fields.nth(1) == Some("V"),
        _ => false,
    }
}

fn parse_gga<'a>(field: &impl Fn(usize) -> Option<&'a str>) -> Option<LocationFix> {
    // Need through altitude (index 9) to treat the sentence as complete.
    if field(9).is_none() {
        return None;
    }
    let utc_seconds_of_day = parse_optional(field(1)?, parse_utc)?;
    let lat = parse_coord(field(2)?, field(3)?, true)?;
    let lon = parse_coord(field(4)?, field(5)?, false)?;
    let fix_quality: u8 = field(6)?.parse().ok()?;
    if fix_quality > 8 || fix_quality == 0 {
        return None;
    }
    let satellites = parse_optional(field(7)?, parse_satellites)?;
    let altitude_raw = field(9)?;
    let altitude_m = parse_optional(altitude_raw, parse_finite)?;
    if altitude_m.is_some() {
        if let Some(unit) = field(10) {
            if !unit.is_empty() && unit != "M" {
                return None;
            }
        }
    }

    Some(LocationFix {
        lat_deg: Some(lat),
        lon_deg: Some(lon),
        altitude_m,
        fix_quality: Some(fix_quality),
        satellites,
        utc_seconds_of_day,
        ..Default::default()
    })
}

fn parse_rmc<'a>(field: &impl Fn(usize) -> Option<&'a str>) -> Option<LocationFix> {
    // Need through the date (index 9) to treat the sentence as complete.
    if field(9).is_none() {
        return None;
    }
    let utc_seconds_of_day = parse_optional(field(1)?, parse_utc)?;
    if field(2)? != "A" {
        return None;
    }
    let lat = parse_coord(field(3)?, field(4)?, true)?;
    let lon = parse_coord(field(5)?, field(6)?, false)?;
    let speed_knots = parse_optional(field(7)?, parse_speed_knots)?;
    let speed_mps = speed_knots.map(|knots| knots * KNOTS_TO_MPS);
    let heading_deg = parse_optional(field(8)?, parse_heading)?;
    let utc_date = parse_optional(field(9)?, parse_date)?;

    Some(LocationFix {
        lat_deg: Some(lat),
        lon_deg: Some(lon),
        speed_mps,
        heading_deg,
        utc_seconds_of_day,
        utc_date,
        ..Default::default()
    })
}

fn parse_hdt<'a>(field: &impl Fn(usize) -> Option<&'a str>) -> Option<LocationFix> {
    let heading_deg = parse_heading(field(1)?)?;
    // HDT reports true heading.
    if field(2)? != "T" {
        return None;
    }
    Some(LocationFix {
        heading_deg: Some(heading_deg),
        ..Default::default()
    })
}

fn parse_optional<T>(raw: &str, parse: fn(&str) -> Option<T>) -> Option<Option<T>> {
    if raw.is_empty() {
        Some(None)
    } else {
        parse(raw).map(Some)
    }
}

fn parse_finite(raw: &str) -> Option<f64> {
    if raw.is_empty() || raw.len() > 32 {
        return None;
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'+'))
    {
        return None;
    }
    let value: f64 = raw.parse().ok()?;
    value.is_finite().then_some(value)
}

fn parse_coord(raw: &str, hemisphere: &str, is_lat: bool) -> Option<f64> {
    if raw.is_empty() || raw.len() > 16 {
        return None;
    }
    let mut dot_seen = false;
    let mut digits_before = 0usize;
    let mut digits_after = 0usize;
    for byte in raw.bytes() {
        match byte {
            b'0'..=b'9' if dot_seen => digits_after += 1,
            b'0'..=b'9' => digits_before += 1,
            b'.' if !dot_seen => dot_seen = true,
            _ => return None,
        }
    }
    if digits_before == 0 || (dot_seen && digits_after == 0) {
        return None;
    }
    let value: f64 = raw.parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let degrees = (value / 100.0).floor();
    let minutes = value - degrees * 100.0;
    if !(0.0..60.0).contains(&minutes) {
        return None;
    }
    let mut coord = degrees + minutes / 60.0;
    let sign = match (is_lat, hemisphere) {
        (true, "N") | (false, "E") => 1.0,
        (true, "S") | (false, "W") => -1.0,
        _ => return None,
    };
    coord *= sign;
    let limit = if is_lat { 90.0 } else { 180.0 };
    (coord >= -limit && coord <= limit).then_some(coord)
}

fn parse_speed_knots(raw: &str) -> Option<f64> {
    let value = parse_finite(raw)?;
    (value >= 0.0).then_some(value)
}

fn parse_heading(raw: &str) -> Option<f64> {
    let value = parse_finite(raw)?;
    (value >= 0.0 && value < 360.0).then_some(value)
}

fn parse_satellites(raw: &str) -> Option<u8> {
    if raw.is_empty() || raw.len() > 2 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value: u8 = raw.parse().ok()?;
    (value <= 99).then_some(value)
}

/// Parse `hhmmss[.sss]` into seconds since 00:00:00 UTC, in `[0, 86400)`.
fn parse_utc(raw: &str) -> Option<f64> {
    if raw.is_empty() || raw.len() > 16 {
        return None;
    }
    let (whole, fraction) = match raw.split_once('.') {
        Some((whole, fraction)) => {
            if fraction.is_empty() || !fraction.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            (whole, Some(fraction))
        }
        None => (raw, None),
    };
    if whole.len() != 6 || !whole.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hours: u32 = whole[0..2].parse().ok()?;
    let minutes: u32 = whole[2..4].parse().ok()?;
    let seconds: u32 = whole[4..6].parse().ok()?;
    if hours >= 24 || minutes >= 60 || seconds >= 60 {
        return None;
    }
    let mut fraction_value = 0.0f64;
    if let Some(fraction) = fraction {
        let mut scale = 0.1f64;
        for byte in fraction.bytes() {
            fraction_value += f64::from(byte - b'0') * scale;
            scale *= 0.1;
        }
    }
    let total = f64::from(hours * 3600 + minutes * 60 + seconds) + fraction_value;
    (0.0..86_400.0).contains(&total).then_some(total)
}

/// Parse `ddmmyy` as a real calendar date in 2000-2099.
fn parse_date(raw: &str) -> Option<UtcDate> {
    if raw.len() != 6 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let day: u8 = raw[0..2].parse().ok()?;
    let month: u8 = raw[2..4].parse().ok()?;
    let year_two_digit: u16 = raw[4..6].parse().ok()?;
    let year = 2000 + year_two_digit;
    if month == 0 || month > 12 || day == 0 {
        return None;
    }
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => return None,
    };
    if day > days_in_month {
        return None;
    }
    Some(UtcDate { year, month, day })
}

fn is_leap_year(year: u16) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn lock(state: &Mutex<Option<LocationFix>>) -> MutexGuard<'_, Option<LocationFix>> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Write side. Not cloneable, so there is a single producer.
#[derive(Default)]
pub struct NmeaStore {
    state: Arc<Mutex<Option<LocationFix>>>,
}

impl NmeaStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reader(&self) -> NmeaReader {
        NmeaReader { state: self.state.clone() }
    }

    /// Parse and merge one NMEA sentence. Returns `false` and leaves the held fix untouched if
    /// the sentence is malformed, oversized, fails its checksum or has out-of-range values.
    pub fn apply_sentence(&self, line: &str) -> bool {
        let Some(update) = parse_sentence(line) else {
            return false;
        };
        let mut state = lock(&self.state);
        let fix = state.get_or_insert_with(LocationFix::default);
        fix.merge(update);
        true
    }

    /// Erase the held fix (phone disconnected or session reset).
    pub fn clear(&self) {
        *lock(&self.state) = None;
    }

    /// Alias for [`Self::clear`].
    pub fn reset(&self) {
        self.clear();
    }
}

impl Drop for NmeaStore {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Read side, cheap to clone and safe to share between threads.
#[derive(Clone)]
pub struct NmeaReader {
    state: Arc<Mutex<Option<LocationFix>>>,
}

impl NmeaReader {
    /// Latest merged fix, or `None` when nothing is held or the store was cleared/dropped.
    pub fn latest(&self) -> Option<LocationFix> {
        *lock(&self.state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a sentence with a correct checksum from a payload without the leading `$`.
    fn sentence(payload: &str) -> String {
        let checksum = payload.bytes().fold(0u8, |acc, b| acc ^ b);
        format!("${payload}*{checksum:02X}")
    }

    fn gga(lat: &str, ns: &str, lon: &str, ew: &str, quality: &str) -> String {
        sentence(&format!(
            "GPGGA,123519,{lat},{ns},{lon},{ew},{quality},08,0.9,545.4,M,46.9,M,,"
        ))
    }

    #[test]
    fn parses_gga_sentence_and_validates_ranges() {
        let fix = parse_sentence(&gga("4807.038", "N", "01131.000", "E", "1")).unwrap();
        assert!((fix.lat_deg.unwrap() - 48.117_3).abs() < 1e-6);
        assert!((fix.lon_deg.unwrap() - 11.516_666_7).abs() < 1e-6);
        assert_eq!(fix.fix_quality, Some(1));
        assert_eq!(fix.satellites, Some(8));
        assert_eq!(fix.altitude_m, Some(545.4));
        assert_eq!(fix.utc_seconds_of_day, Some(45_319.0));
        assert_eq!(fix.speed_mps, None);
        assert_eq!(fix.heading_deg, None);
        assert_eq!(fix.utc_date, None);

        // GN talker and southern/western hemispheres.
        let south = parse_sentence(&sentence(
            "GNGGA,123519,4807.038,S,01131.000,W,1,08,0.9,10.0,M,46.9,M,,",
        ))
        .unwrap();
        assert!((south.lat_deg.unwrap() + 48.117_3).abs() < 1e-6);
        assert!((south.lon_deg.unwrap() + 11.516_666_7).abs() < 1e-6);

        // Exact limits are allowed; anything beyond is rejected.
        let north_pole = parse_sentence(&sentence(
            "GPGGA,000000,9000.000,N,18000.000,E,1,01,0.9,0.0,M,0.0,M,,",
        ))
        .unwrap();
        assert_eq!(north_pole.lat_deg, Some(90.0));
        assert_eq!(north_pole.lon_deg, Some(180.0));
        for (lat, ns, lon, ew) in [
            ("9000.001", "N", "01131.000", "E"),
            ("9507.038", "N", "01131.000", "E"),
            ("4860.000", "N", "01131.000", "E"),
            ("4807.038", "X", "01131.000", "E"),
            ("4807.038", "N", "18000.001", "E"),
            ("4807.038", "N", "18131.000", "E"),
            ("4807.038", "N", "01160.000", "E"),
            ("4807.038", "N", "01131.000", "Z"),
        ] {
            assert!(
                parse_sentence(&gga(lat, ns, lon, ew, "1")).is_none(),
                "accepted {lat} {ns} {lon} {ew}"
            );
        }

        // Invalid fix quality is not a fix.
        assert!(parse_sentence(&gga("4807.038", "N", "01131.000", "E", "0")).is_none());
        assert!(parse_sentence(&gga("4807.038", "N", "01131.000", "E", "9")).is_none());
    }

    #[test]
    fn parses_rmc_and_hdt_and_merges_into_latest_fix() {
        let store = NmeaStore::new();
        let reader = store.reader();
        assert_eq!(reader.latest(), None);

        assert!(store.apply_sentence(&sentence(
            "GPRMC,123519,A,4807.038,N,01131.000,E,022.4,084.4,020126,003.1,W"
        )));
        let rmc = reader.latest().unwrap();
        assert_eq!(rmc.utc_date, Some(UtcDate { year: 2026, month: 1, day: 2 }));
        assert_eq!(rmc.utc_seconds_of_day, Some(45_319.0));
        assert!((rmc.speed_mps.unwrap() - 22.4 * 1852.0 / 3600.0).abs() < 1e-9);
        assert!((rmc.heading_deg.unwrap() - 84.4).abs() < 1e-9);
        assert_eq!(rmc.altitude_m, None);

        // Empty optional fields are allowed and leave previous values intact.
        assert!(store.apply_sentence(&sentence("GNRMC,123520,A,4807.100,N,01131.100,E,,,,")));
        let rmc2 = reader.latest().unwrap();
        assert!((rmc2.lat_deg.unwrap() - (48.0 + 7.1 / 60.0)).abs() < 1e-6);
        assert_eq!(rmc2.utc_date, Some(UtcDate { year: 2026, month: 1, day: 2 }));
        assert!((rmc2.speed_mps.unwrap() - 22.4 * 1852.0 / 3600.0).abs() < 1e-9);

        assert!(store.apply_sentence(&sentence("GPGGA,123520,4807.100,N,01131.100,E,1,09,0.8,100.5,M,46.9,M,,")));
        assert!(store.apply_sentence(&sentence("GNHDT,274.07,T")));
        let fix = reader.latest().unwrap();
        assert_eq!(fix.fix_quality, Some(1));
        assert_eq!(fix.satellites, Some(9));
        assert_eq!(fix.altitude_m, Some(100.5));
        assert_eq!(fix.heading_deg, Some(274.07));
        assert_eq!(fix.utc_date, Some(UtcDate { year: 2026, month: 1, day: 2 }));

        // Heading bounds and HDT unit are validated.
        assert!(parse_sentence(&sentence("GPHDT,0.0,T")).is_some());
        assert!(parse_sentence(&sentence("GPHDT,359.999,T")).is_some());
        for bad in ["360.0", "-0.1", "nan", "inf"] {
            assert!(parse_sentence(&sentence(&format!("GPHDT,{bad},T"))).is_none(), "{bad}");
        }
        assert!(parse_sentence(&sentence("GPHDT,90.0,M")).is_none());
        assert!(parse_sentence(&sentence("GPHDT,90.0")).is_none());

        // RMC void status, negative speed, bad course/date rejected.
        assert!(parse_sentence(&sentence(
            "GPRMC,123519,V,4807.038,N,01131.000,E,022.4,084.4,020126,003.1,W"
        ))
        .is_none());
        assert!(parse_sentence(&sentence(
            "GPRMC,123519,A,4807.038,N,01131.000,E,-1.0,084.4,020126,003.1,W"
        ))
        .is_none());
        assert!(parse_sentence(&sentence(
            "GPRMC,123519,A,4807.038,N,01131.000,E,1.0,360.0,020126,003.1,W"
        ))
        .is_none());
        for date in ["000126", "320126", "290226", "011326", "020126x"] {
            assert!(
                parse_sentence(&sentence(&format!(
                    "GPRMC,123519,A,4807.038,N,01131.000,E,1.0,1.0,{date},,"
                )))
                .is_none(),
                "{date}"
            );
        }
        // 2024 was a leap year.
        assert_eq!(
            parse_date("290224"),
            Some(UtcDate { year: 2024, month: 2, day: 29 })
        );
    }

    #[test]
    fn detects_valid_no_fix_gga_and_void_rmc_without_matching_other_sentences() {
        let valid_gga = gga("4807.038", "N", "01131.000", "E", "1");
        let no_fix_gga = gga("4807.038", "N", "01131.000", "E", "0");
        assert!(!sentence_reports_no_fix(&valid_gga));
        assert!(sentence_reports_no_fix(&no_fix_gga));
        assert!(sentence_reports_no_fix(&sentence(
            "GNGGA,123519,4807.038,N,01131.000,E,0,00,99.9,545.4,M,46.9,M,,"
        )));

        let active_rmc = sentence("GPRMC,123519,A,4807.038,N,01131.000,E,022.4,084.4,020126,003.1,W");
        let void_rmc = sentence("GPRMC,123519,V,4807.038,N,01131.000,E,022.4,084.4,020126,003.1,W");
        assert!(!sentence_reports_no_fix(&active_rmc));
        assert!(sentence_reports_no_fix(&void_rmc));
        assert!(sentence_reports_no_fix(&sentence("GNRMC,123519,V,,,,,,,020126,,")));

        assert!(!sentence_reports_no_fix(&sentence("GPHDT,090.0,T")));
        assert!(!sentence_reports_no_fix(&sentence("GPGLL,4807.038,N,01131.000,E,123519,A")));

        // A bad checksum, malformed framing or oversized line never clears the fix.
        let star = no_fix_gga.find('*').unwrap();
        let bad_digit = if no_fix_gga.as_bytes()[star + 1] == b'0' { '1' } else { '0' };
        let wrong_checksum = format!(
            "{}{}{}",
            &no_fix_gga[..star + 1],
            bad_digit,
            &no_fix_gga[star + 2..]
        );
        assert!(!sentence_reports_no_fix(&wrong_checksum));
        assert!(!sentence_reports_no_fix("not nmea"));
        assert!(!sentence_reports_no_fix(&format!(
            "{no_fix_gga}{}",
            "0".repeat(MAX_SENTENCE_BYTES)
        )));
    }

    #[test]
    fn rejects_bad_checksums_and_malformed_or_oversized_lines() {
        let good = gga("4807.038", "N", "01131.000", "E", "1");
        assert!(parse_sentence(&good).is_some());
        assert!(parse_sentence(&good.replace("*", "*00")).is_none());

        let store = NmeaStore::new();
        let reader = store.reader();
        assert!(store.apply_sentence(&good));
        let before = reader.latest();

        let star = good.find('*').unwrap();
        let bad_digit = if good.as_bytes()[star + 1] == b'0' { '1' } else { '0' };
        let bad_checksum = format!(
            "{}{}{}",
            &good[..star + 1],
            bad_digit,
            &good[star + 2..]
        );
        let wrong_checksum = format!("{}FF", &good[..star + 1]);
        let oversized_payload = format!(
            "GPGGA,123519,4807.038,N,01131.000,E,1,08,0.9,545.4,M,46.9,M,,{}",
            "0".repeat(MAX_SENTENCE_BYTES)
        );
        let oversized = sentence(&oversized_payload);
        assert!(oversized.len() > MAX_SENTENCE_BYTES);
        assert!(parse_sentence(&oversized).is_none());

        let malformed = [
            String::new(),
            "   ".into(),
            "GPGGA,123519,4807.038,N,01131.000,E,1,08,0.9,545.4,M,46.9,M,,".into(),
            "$GPGGA,123519,4807.038,N,01131.000,E,1,08,0.9,545.4,M,46.9,M,,*".into(),
            "$GPGGA,123519,4807.038,N,01131.000,E,1,08,0.9,545.4,M,46.9,M,,*ZZ".into(),
            "$GPGGA,123519,4807.038,N,01131.000,E,1,08,0.9,545.4,M,46.9,M,,*000".into(),
            "$GPGGA,123519,4807.038,N,01131.000,E,1,08,0.9,545.4,M,46.9,M,,*41extra".into(),
            "$GPGGA,123519,4807.038,N,01131.000,E,1,08\u{0}*00".into(),
            sentence("GPGLL,4807.038,N,01131.000,E,123519,A"),
            sentence("GPGGA,123519,4807.038,N,01131.000,E,1,08"),
            sentence("GPGGA,240000,4807.038,N,01131.000,E,1,08,0.9,1.0,M,0.0,M,,"),
            sentence("GPGGA,126000,4807.038,N,01131.000,E,1,08,0.9,1.0,M,0.0,M,,"),
            sentence("GPGGA,123519,4807.038,N,01131.000,E,1,999,0.9,1.0,M,0.0,M,,"),
            sentence("GPGGA,123519,4807.038,N,01131.000,E,1,08,0.9,1.0,X,0.0,M,,"),
            sentence("GPGGA,123519,4807.038,,01131.000,E,1,08,0.9,1.0,M,0.0,M,,"),
            sentence("GPGGA,123519,4807.038,N,01131.000,E,1,08,0.9,,\u{7f},,M,,"),
        ];
        assert!(parse_sentence(&bad_checksum).is_none());
        assert!(parse_sentence(&wrong_checksum).is_none());
        for line in &malformed {
            assert!(parse_sentence(line).is_none(), "accepted {line:?}");
            assert!(!store.apply_sentence(line), "stored {line:?}");
        }
        assert_eq!(reader.latest(), before, "rejected input must not change the fix");
    }

    #[test]
    fn debug_redacts_precise_coordinates() {
        let fix = LocationFix {
            lat_deg: Some(48.117_3),
            lon_deg: Some(11.516_666_7),
            speed_mps: Some(11.5),
            heading_deg: Some(84.4),
            altitude_m: Some(545.4),
            fix_quality: Some(1),
            satellites: Some(8),
            utc_seconds_of_day: Some(45_319.0),
            utc_date: Some(UtcDate { year: 2026, month: 1, day: 2 }),
        };
        let text = format!("{fix:?}");
        assert!(text.contains("<redacted>"));
        for secret in ["48.117", "11.516", "lat_deg: Some(4", "lon_deg: Some(1"] {
            assert!(!text.contains(secret), "debug leaked {secret}: {text}");
        }
        assert!(text.contains("speed_mps"));
        assert!(text.contains("satellites"));
    }

    #[test]
    fn clear_and_drop_erase_the_fix_for_every_reader() {
        let store = NmeaStore::new();
        let reader = store.reader();
        let clone = reader.clone();
        assert!(store.apply_sentence(&gga("4807.038", "N", "01131.000", "E", "1")));
        assert!(clone.latest().is_some());
        store.clear();
        assert_eq!(reader.latest(), None);
        store.reset();
        assert_eq!(clone.latest(), None);

        assert!(store.apply_sentence(&sentence("GPHDT,10.0,T")));
        assert!(clone.latest().is_some());
        drop(store);
        assert_eq!(reader.latest(), None, "dropping the producer clears shared state");
        assert_eq!(clone.latest(), None);
    }
}
