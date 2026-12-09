use std::fmt;

/// Synthetic/fixed GNSS fix used only for explicit test or operator-enabled sources.
///
/// This type intentionally carries no live-sensor API. Callers must not populate it
/// from implicit/background device location.
#[derive(Debug, Clone, PartialEq)]
pub struct SyntheticGnssFix {
    /// UTC time as `hhmmss.ss` (NMEA field 1 / GPRMC field 1).
    pub utc_hhmmss_ss: String,
    /// Latitude in decimal degrees. Positive = north.
    pub latitude_deg: f64,
    /// Longitude in decimal degrees. Positive = east.
    pub longitude_deg: f64,
    /// Speed over ground in knots.
    pub speed_knots: f64,
    /// Course over ground in degrees.
    pub course_deg: f64,
    /// Fix date as `ddmmyy` (GPRMC field 9).
    pub date_ddmmyy: String,
    /// GPRMC status: `A` = valid, `V` = invalid. `X` is representable but rejected by default.
    pub status: GprmcStatus,
    /// Horizontal dilution of precision for GPGGA.
    pub hdop: f64,
    /// Number of satellites for GPGGA.
    pub satellites: u8,
    /// Altitude meters for GPGGA.
    pub altitude_m: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GprmcStatus {
    Active,
    Void,
}

impl GprmcStatus {
    pub fn as_char(self) -> char {
        match self {
            Self::Active => 'A',
            Self::Void => 'V',
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocationError {
    InvalidStatus(char),
    InvalidLatitude,
    InvalidLongitude,
    InvalidSpeed,
    InvalidCourse,
    InvalidUtc,
    InvalidDate,
    InvalidChecksum,
    InvalidSentence,
    UnsupportedSentenceType(String),
    StaleFix,
}

impl fmt::Display for LocationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidStatus(c) => write!(f, "invalid GPRMC status: {c}"),
            Self::InvalidLatitude => write!(f, "latitude out of range"),
            Self::InvalidLongitude => write!(f, "longitude out of range"),
            Self::InvalidSpeed => write!(f, "speed out of range"),
            Self::InvalidCourse => write!(f, "course out of range"),
            Self::InvalidUtc => write!(f, "invalid UTC time"),
            Self::InvalidDate => write!(f, "invalid UTC date"),
            Self::InvalidChecksum => write!(f, "invalid NMEA checksum"),
            Self::InvalidSentence => write!(f, "invalid NMEA sentence"),
            Self::UnsupportedSentenceType(t) => write!(f, "unsupported NMEA sentence type: {t}"),
            Self::StaleFix => write!(f, "stale GNSS fix"),
        }
    }
}

impl std::error::Error for LocationError {}

impl SyntheticGnssFix {
    /// A clearly synthetic fixture (null-island-adjacent test coordinates) for offline tests.
    /// Not a real device location.
    pub fn synthetic_test_fixture() -> Self {
        Self {
            utc_hhmmss_ss: "123519.00".into(),
            latitude_deg: 0.0000,
            longitude_deg: 0.0000,
            speed_knots: 0.0,
            course_deg: 0.0,
            date_ddmmyy: "010126".into(),
            status: GprmcStatus::Active,
            hdop: 1.0,
            satellites: 4,
            altitude_m: 0.0,
        }
    }

    pub fn validate(&self) -> Result<(), LocationError> {
        if !is_valid_nmea_utc(&self.utc_hhmmss_ss) {
            return Err(LocationError::InvalidUtc);
        }
        if !is_valid_nmea_date(&self.date_ddmmyy) {
            return Err(LocationError::InvalidDate);
        }
        if !self.latitude_deg.is_finite() || self.latitude_deg < -90.0 || self.latitude_deg > 90.0 {
            return Err(LocationError::InvalidLatitude);
        }
        if !self.longitude_deg.is_finite() || self.longitude_deg < -180.0 || self.longitude_deg > 180.0 {
            return Err(LocationError::InvalidLongitude);
        }
        if !self.speed_knots.is_finite() || self.speed_knots < 0.0 {
            return Err(LocationError::InvalidSpeed);
        }
        if !self.course_deg.is_finite() || self.course_deg < 0.0 || self.course_deg > 360.0 {
            return Err(LocationError::InvalidCourse);
        }
        match self.status {
            GprmcStatus::Active | GprmcStatus::Void => Ok(()),
        }
    }

    pub fn to_gprmc_sentence(&self) -> Result<String, LocationError> {
        self.validate()?;
        let (lat, ns) = format_lat(self.latitude_deg);
        let (lon, ew) = format_lon(self.longitude_deg);
        let body = format!(
            "GPRMC,{},{},{},{},{},{},{:.2},{:.2},{},,,",
            self.utc_hhmmss_ss,
            self.status.as_char(),
            lat,
            ns,
            lon,
            ew,
            self.speed_knots,
            self.course_deg,
            self.date_ddmmyy,
        );
        Ok(with_checksum(&body))
    }

    pub fn to_gpgga_sentence(&self) -> Result<String, LocationError> {
        self.validate()?;
        let (lat, ns) = format_lat(self.latitude_deg);
        let (lon, ew) = format_lon(self.longitude_deg);
        let quality = match self.status {
            GprmcStatus::Active => 1,
            GprmcStatus::Void => 0,
        };
        let body = format!(
            "GPGGA,{},{},{},{},{},{},{:02},{:.1},{:.1},M,0.0,M,,",
            self.utc_hhmmss_ss, lat, ns, lon, ew, quality, self.satellites, self.hdop, self.altitude_m,
        );
        Ok(with_checksum(&body))
    }
}

fn is_valid_nmea_utc(s: &str) -> bool {
    // hhmmss.ss
    let bytes = s.as_bytes();
    if bytes.len() != 9 || bytes[6] != b'.' {
        return false;
    }
    if !bytes[..6].iter().all(u8::is_ascii_digit) || !bytes[7..].iter().all(u8::is_ascii_digit) {
        return false;
    }
    let hh = s[0..2].parse::<u32>().ok();
    let mm = s[2..4].parse::<u32>().ok();
    let ss = s[4..6].parse::<u32>().ok();
    matches!((hh, mm, ss), (Some(h), Some(m), Some(sec)) if h <= 23 && m <= 59 && sec <= 60)
}

fn is_valid_nmea_date(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 6 || !bytes.iter().all(u8::is_ascii_digit) {
        return false;
    }
    let dd = s[0..2].parse::<u32>().ok();
    let mm = s[2..4].parse::<u32>().ok();
    matches!((dd, mm), (Some(d), Some(m)) if (1..=31).contains(&d) && (1..=12).contains(&m))
}

fn format_lat(deg: f64) -> (String, char) {
    let abs = deg.abs();
    let d = abs.trunc() as u32;
    let m = (abs - d as f64) * 60.0;
    (format!("{:02}{:07.4}", d, m), if deg >= 0.0 { 'N' } else { 'S' })
}

fn format_lon(deg: f64) -> (String, char) {
    let abs = deg.abs();
    let d = abs.trunc() as u32;
    let m = (abs - d as f64) * 60.0;
    (format!("{:03}{:07.4}", d, m), if deg >= 0.0 { 'E' } else { 'W' })
}

pub fn nmea_checksum(body: &str) -> u8 {
    body.bytes().fold(0u8, |acc, b| acc ^ b)
}

pub fn with_checksum(body: &str) -> String {
    format!("${}*{:02X}", body, nmea_checksum(body))
}

/// Validates an NMEA sentence checksum and basic framing.
/// Does not parse coordinates; use for rejecting malformed/stale-ineligible payloads.
pub fn validate_nmea_sentence(sentence: &str) -> Result<&str, LocationError> {
    let sentence = sentence.trim();
    let body = sentence.strip_prefix('$').ok_or(LocationError::InvalidSentence)?;
    let (payload, checksum) = body.split_once('*').ok_or(LocationError::InvalidSentence)?;
    if checksum.len() != 2 || payload.is_empty() {
        return Err(LocationError::InvalidSentence);
    }
    let expected = u8::from_str_radix(checksum, 16).map_err(|_| LocationError::InvalidChecksum)?;
    if nmea_checksum(payload) != expected {
        return Err(LocationError::InvalidChecksum);
    }
    let sentence_type = payload.split(',').next().unwrap_or("");
    if sentence_type.is_empty() {
        return Err(LocationError::InvalidSentence);
    }
    Ok(sentence_type)
}

/// Returns true when the sentence is a GPRMC whose status field is Active (`A`).
/// Invalid/void/missing status returns false.
pub fn gprmc_status_is_active(sentence: &str) -> Result<bool, LocationError> {
    let ty = validate_nmea_sentence(sentence)?;
    if ty != "GPRMC" {
        return Err(LocationError::UnsupportedSentenceType(ty.to_string()));
    }
    let body = &sentence.trim()[1..sentence.trim().len() - 3];
    let fields: Vec<&str> = body.split(',').collect();
    // GPRMC,utc,status,...
    let status = fields.get(2).ok_or(LocationError::InvalidSentence)?;
    match *status {
        "A" => Ok(true),
        "V" => Ok(false),
        // 'X' or unknown: not accepted as a valid active fix.
        other => {
            if other.len() == 1 {
                Err(LocationError::InvalidStatus(other.chars().next().unwrap()))
            } else {
                Err(LocationError::InvalidSentence)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_fixture_generates_valid_gprmc_and_gpgga() {
        let fix = SyntheticGnssFix::synthetic_test_fixture();
        let gprmc = fix.to_gprmc_sentence().unwrap();
        let gpgga = fix.to_gpgga_sentence().unwrap();
        assert_eq!(validate_nmea_sentence(&gprmc).unwrap(), "GPRMC");
        assert_eq!(validate_nmea_sentence(&gpgga).unwrap(), "GPGGA");
        assert!(gprmc_status_is_active(&gprmc).unwrap());
        assert!(gprmc.contains(",A,"));
        assert!(gpgga.contains(",1,"));
    }

    #[test]
    fn invalid_checksum_is_rejected() {
        let fix = SyntheticGnssFix::synthetic_test_fixture();
        let mut gprmc = fix.to_gprmc_sentence().unwrap();
        let last = gprmc.pop().unwrap();
        gprmc.push(if last == '0' { '1' } else { '0' });
        assert!(matches!(validate_nmea_sentence(&gprmc), Err(LocationError::InvalidChecksum)));
    }

    #[test]
    fn void_fix_is_not_active() {
        let mut fix = SyntheticGnssFix::synthetic_test_fixture();
        fix.status = GprmcStatus::Void;
        let gprmc = fix.to_gprmc_sentence().unwrap();
        assert_eq!(gprmc_status_is_active(&gprmc).unwrap(), false);
    }

    #[test]
    fn out_of_range_coordinates_rejected() {
        let mut fix = SyntheticGnssFix::synthetic_test_fixture();
        fix.latitude_deg = 91.0;
        assert!(matches!(fix.to_gprmc_sentence(), Err(LocationError::InvalidLatitude)));
        fix.latitude_deg = 0.0;
        fix.longitude_deg = -181.0;
        assert!(matches!(fix.to_gprmc_sentence(), Err(LocationError::InvalidLongitude)));
    }

    #[test]
    fn invalid_status_field_rejected() {
        let body = "GPRMC,123519.00,X,0000.0000,N,00000.0000,E,0.00,0.00,010126,,,";
        let sentence = with_checksum(body);
        assert!(matches!(gprmc_status_is_active(&sentence), Err(LocationError::InvalidStatus('X'))));
    }
}
