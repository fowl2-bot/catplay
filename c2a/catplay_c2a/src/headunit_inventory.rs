//! Persistent inventory of the distinct head-unit capability sets seen in /info.
//!
//! One file per distinct capability set, `<persist_dir>/headunit_inventory/<sha256>.json`,
//! so a firmware update that changes anything recorded here, or a different car,
//! adds an entry. An entry is written once and never rewritten: the dongle has no
//! RTC, and rewriting would only wear the flash. The oldest written entry is
//! evicted first.
//!
//! Only what should hold between firmware updates is recorded. Left out on
//! purpose: night mode, limited UI, modes, status flags, and the initial and
//! adjacent view areas, which describe the layout active when a session starts.
//! `car_enabled` is the car's SETUP answer limited to what this build offers, so
//! runtime settings such as the video codec limit do not affect it; a CatPlay
//! update that offers more features can add an entry.
//!
//! The snapshot is an allowlist: nothing is copied from /info unless it is named
//! below, and no free-form string from the car is ever stored. Names, UUIDs,
//! serials, Bluetooth/MAC addresses, manufacturer, model, revision strings, EDID,
//! icons and URLs are all absent. HID report descriptors appear as a parsed
//! summary plus a SHA-256 of their bytes.
//!
//! Best effort only: nothing here returns an error to the session.
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::SystemTime,
};

use catplay_carplay::msg::{ControllerFeature, Display, DisplayFeature, HidDevice, InfoMessageResponse, ViewArea};
use chrono::{DateTime, SecondsFormat, Utc};
use log::{debug, info, warn};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::headunit_diagnostics::ControllerCapabilities;

pub const DIRECTORY: &str = "headunit_inventory";
const SCHEMA_VERSION: u8 = 2;
const MAX_ENTRIES: usize = 10;
const MAX_ENTRY_BYTES: usize = 64 * 1024;

const MAX_DISPLAYS: usize = 4;
const MAX_VIEW_AREAS: usize = 8;
const MAX_HID_DEVICES: usize = 8;
const MAX_HID_REPORTS: usize = 16;
const MAX_HID_USAGES: usize = 8;
const MAX_AUDIO_FORMATS: usize = 32;

#[derive(Serialize)]
pub struct Capabilities {
    schema: u8,
    /// Features the car enabled in its SETUP answer to this dongle.
    car_enabled: CarEnabled,
    airplay_features: u64,
    extended_features: Vec<String>,
    hevc_info: bool,
    right_hand_drive: bool,
    displays: Vec<DisplayEntry>,
    hid: Vec<HidEntry>,
    audio_formats: Vec<AudioEntry>,
    /// Some list was longer than its cap.
    truncated: bool,
}

#[derive(Serialize)]
struct CarEnabled {
    alt_screen: bool,
    hevc: bool,
    view_areas: bool,
    corner_masks: bool,
    vehicle_state_protocol: bool,
    session_management: bool,
}

#[derive(Serialize)]
struct DisplayEntry {
    width_px: u32,
    height_px: u32,
    width_mm: u32,
    height_mm: u32,
    max_fps: Option<u32>,
    stream_type: Option<String>,
    knob: bool,
    low_fidelity_touch: bool,
    high_fidelity_touch: bool,
    touchpad: bool,
    primary_input_device: Option<String>,
    view_areas: Vec<ViewAreaEntry>,
    view_area_transition_control: Option<bool>,
    corner_masks: Option<bool>,
}

#[derive(Serialize)]
struct ViewAreaEntry {
    /// `[x, y, width, height]` in display pixels.
    rect: [i32; 4],
    safe_area: Option<[i32; 4]>,
    status_bar_edge: Option<u64>,
    transition_control: Option<bool>,
}

#[derive(Serialize)]
struct HidEntry {
    /// Index into `displays`, replacing the display UUID.
    display: Option<usize>,
    descriptor_len: usize,
    descriptor_sha256: String,
    /// `(usage page, usage)` of each top-level collection.
    applications: Vec<(u32, u32)>,
    usage_pages: Vec<u32>,
    reports: Vec<HidReport>,
    /// The descriptor did not parse completely or exceeded a cap.
    partial: bool,
}

#[derive(Serialize)]
struct HidReport {
    kind: &'static str,
    id: u8,
    bits: u32,
}

#[derive(Serialize, PartialEq, Eq, PartialOrd, Ord)]
struct AudioEntry {
    stream_type: String,
    audio_type: Option<String>,
    /// Hex of the format bit set.
    input: Option<String>,
    output: Option<String>,
}

impl Capabilities {
    pub fn from_car_info(car: &InfoMessageResponse, car_enabled: &[ControllerFeature]) -> Self {
        let enabled = ControllerCapabilities::from_enabled(car_enabled);
        let mut truncated = car.displays.len() > MAX_DISPLAYS
            || car.displays.iter().any(|d| {
                d.view_areas
                    .as_ref()
                    .is_some_and(|v| v.len() > MAX_VIEW_AREAS)
            })
            || car.hid_devices.len() > MAX_HID_DEVICES;

        let mut extended_features: Vec<String> = car
            .extended_features
            .iter()
            .map(|f| format!("{f:?}"))
            .collect();
        extended_features.sort();
        extended_features.dedup();

        // The car may list devices and formats in any order.
        let mut hid: Vec<(Option<usize>, String, HidEntry)> = car
            .hid_devices
            .iter()
            .map(|device| hid_entry(device, &car.displays))
            .map(|entry| (entry.display, entry.descriptor_sha256.clone(), entry))
            .collect();
        hid.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        hid.truncate(MAX_HID_DEVICES);

        let mut audio_formats: Vec<AudioEntry> = car
            .audio_formats
            .iter()
            .map(|f| AudioEntry {
                stream_type: format!("{:?}", f.stream_type),
                audio_type: f.audio_type.as_ref().map(|t| format!("{t:?}")),
                input: f.audio_input_formats.map(|v| format!("{:x}", v.bits())),
                output: f.audio_output_formats.map(|v| format!("{:x}", v.bits())),
            })
            .collect();
        audio_formats.sort();
        audio_formats.dedup();
        truncated |= audio_formats.len() > MAX_AUDIO_FORMATS;
        audio_formats.truncate(MAX_AUDIO_FORMATS);

        Self {
            schema: SCHEMA_VERSION,
            car_enabled: CarEnabled {
                alt_screen: enabled.alt_screen,
                hevc: enabled.hevc,
                view_areas: enabled.view_areas,
                corner_masks: enabled.corner_masks,
                vehicle_state_protocol: enabled.vehicle_state_protocol,
                session_management: enabled.session_management,
            },
            airplay_features: car.features.bits(),
            extended_features,
            hevc_info: car.hevc_info.is_some(),
            right_hand_drive: car.right_hand_drive.to_bool(),
            displays: car
                .displays
                .iter()
                .take(MAX_DISPLAYS)
                .map(display_entry)
                .collect(),
            hid: hid.into_iter().map(|(_, _, entry)| entry).collect(),
            audio_formats,
            truncated,
        }
    }

    /// SHA-256 of the canonical JSON: fixed field order, unordered lists sorted.
    fn fingerprint(&self) -> Result<String, serde_json::Error> {
        Ok(sha256_hex(&serde_json::to_vec(self)?))
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn display_entry(display: &Display) -> DisplayEntry {
    DisplayEntry {
        width_px: display.width_pixels,
        height_px: display.height_pixels,
        width_mm: display.width_physical,
        height_mm: display.height_physical,
        max_fps: display.max_fps,
        stream_type: display.stream_type.as_ref().map(|t| format!("{t:?}")),
        knob: display.features.contains(DisplayFeature::KNOBS),
        low_fidelity_touch: display.features.contains(DisplayFeature::LOWFI_TOUCH),
        high_fidelity_touch: display.features.contains(DisplayFeature::HIGHFI_TOUCH),
        touchpad: display.features.contains(DisplayFeature::TOUCHPAD),
        primary_input_device: display
            .primary_input_device
            .as_ref()
            .map(|v| format!("{v:?}")),
        view_areas: display
            .view_areas
            .iter()
            .flatten()
            .take(MAX_VIEW_AREAS)
            .map(view_area_entry)
            .collect(),
        view_area_transition_control: display
            .view_area_transition_control
            .as_ref()
            .map(|v| v.to_bool()),
        corner_masks: display.corner_masks.as_ref().map(|v| v.to_bool()),
    }
}

fn view_area_entry(area: &ViewArea) -> ViewAreaEntry {
    ViewAreaEntry {
        rect: [area.origin_x_pixels, area.origin_y_pixels, area.width_pixels, area.height_pixels],
        safe_area: area
            .safe_area
            .as_ref()
            .map(|s| [s.origin_x_pixels, s.origin_y_pixels, s.width_pixels, s.height_pixels]),
        status_bar_edge: area.view_area_status_bar_edge,
        transition_control: area
            .view_area_transition_control
            .as_ref()
            .map(|v| v.to_bool()),
    }
}

/// Summarizes a HID report descriptor (HID 1.11 §6.2.2).
fn hid_entry(device: &HidDevice, displays: &[Display]) -> HidEntry {
    let bytes: &[u8] = device.hid_descriptor.as_ref();
    let mut applications = Vec::new();
    let mut usage_pages = BTreeSet::new();
    let mut reports: Vec<HidReport> = Vec::new();
    let mut partial = false;

    // Global items: usage page, report size, report id, report count.
    let mut global = (0u32, 0u32, 0u8, 0u32);
    let mut stack = Vec::new();
    let mut usage = None;
    let mut depth = 0u32;
    let mut at = 0;
    while at < bytes.len() {
        let prefix = bytes[at];
        if prefix == 0xfe {
            // Long item: size byte, tag byte, data.
            let Some(&size) = bytes.get(at + 1) else {
                partial = true;
                break;
            };
            at += 3 + usize::from(size);
            partial |= at > bytes.len();
            continue;
        }
        let size = [0, 1, 2, 4][usize::from(prefix & 3)];
        let Some(data) = bytes.get(at + 1..at + 1 + size) else {
            partial = true;
            break;
        };
        at += 1 + size;
        let value = data
            .iter()
            .rev()
            .fold(0u32, |v, &b| (v << 8) | u32::from(b));
        match prefix & 0xfc {
            0x04 => {
                global.0 = value;
                if usage_pages.len() < MAX_HID_USAGES {
                    usage_pages.insert(value);
                } else {
                    partial |= !usage_pages.contains(&value);
                }
            }
            0x74 => global.1 = value,
            0x84 => global.2 = value as u8,
            0x94 => global.3 = value,
            0xa4 if stack.len() < MAX_HID_USAGES => stack.push(global),
            0xa4 => partial = true,
            0xb4 => match stack.pop() {
                Some(saved) => global = saved,
                None => partial = true,
            },
            0x08 => usage = usage.or(Some(value)),
            // Main items consume the local usage.
            0xa0 => {
                if depth == 0 {
                    if applications.len() < MAX_HID_USAGES {
                        applications.push((global.0, usage.unwrap_or(0)));
                    } else {
                        partial = true;
                    }
                }
                depth = depth.saturating_add(1);
                usage = None;
            }
            0xc0 => {
                partial |= depth == 0;
                depth = depth.saturating_sub(1);
                usage = None;
            }
            tag @ (0x80 | 0x90 | 0xb0) => {
                let kind = match tag {
                    0x80 => "input",
                    0x90 => "output",
                    _ => "feature",
                };
                let bits = global.1.saturating_mul(global.3);
                let full = reports.len() >= MAX_HID_REPORTS;
                match reports
                    .iter_mut()
                    .find(|r| r.kind == kind && r.id == global.2)
                {
                    Some(report) => report.bits = report.bits.saturating_add(bits),
                    None if !full => reports.push(HidReport { kind, id: global.2, bits }),
                    None => partial = true,
                }
                usage = None;
            }
            _ => {}
        }
    }

    HidEntry {
        display: displays
            .iter()
            .take(MAX_DISPLAYS)
            .position(|d| d.uuid == device.display_uuid),
        descriptor_len: bytes.len(),
        descriptor_sha256: sha256_hex(bytes),
        applications,
        usage_pages: usage_pages.into_iter().collect(),
        reports,
        partial: partial || depth != 0,
    }
}

/// What is read back from an existing entry.
#[derive(Deserialize)]
struct Metadata {
    fingerprint: String,
    sequence: u64,
}

#[derive(Serialize)]
struct Entry<'a> {
    fingerprint: &'a str,
    /// Write order, independent of the clock; the lowest is evicted first.
    sequence: u64,
    /// Informational only: the dongle's clock may be wrong.
    first_seen_at: String,
    catplay_version: &'static str,
    capabilities: &'a Capabilities,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    New,
    Unchanged,
}

/// Records the car on a separate thread so that flash latency never reaches the
/// session. Does nothing without a `persist_dir`.
pub fn record_in_background(
    persist_dir: Option<&Path>,
    car: &InfoMessageResponse,
    car_enabled: &[ControllerFeature],
) -> Option<JoinHandle<()>> {
    let Some(persist_dir) = persist_dir else {
        debug!("Head-unit inventory disabled: persist_dir is not configured");
        return None;
    };
    let persist_dir: PathBuf = persist_dir.to_owned();
    let capabilities = Capabilities::from_car_info(car, car_enabled);
    std::thread::Builder::new()
        .name("hu-inventory".into())
        .spawn(move || match record(&persist_dir, &capabilities, SystemTime::now()) {
            Ok(Outcome::New) => info!("Head-unit inventory: recorded a new capability set"),
            Ok(Outcome::Unchanged) => {}
            Err(err) => warn_once(&err),
        })
        .map_err(|err| warn_once(&err))
        .ok()
}

fn warn_once(err: &io::Error) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        warn!("Head-unit inventory not saved: {err}");
    }
}

/// `persist_dir` must already exist; only the inventory directory is created.
pub fn record(persist_dir: &Path, capabilities: &Capabilities, now: SystemTime) -> io::Result<Outcome> {
    static WRITER: Mutex<()> = Mutex::new(());
    let _writer = WRITER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let dir = persist_dir.join(DIRECTORY);
    match fs::create_dir(&dir) {
        Err(err) if err.kind() != io::ErrorKind::AlreadyExists => return Err(err),
        _ => {}
    }
    if !fs::symlink_metadata(&dir)?.is_dir() {
        return Err(io::Error::other("inventory path is not a directory"));
    }

    let fingerprint = capabilities.fingerprint()?;
    let path = dir.join(format!("{fingerprint}.json"));
    // A missing or damaged entry is simply written afresh.
    if read_metadata(&path).is_some_and(|m| m.fingerprint == fingerprint) {
        return Ok(Outcome::Unchanged);
    }

    let others: Vec<(u64, PathBuf)> = scan(&dir)?
        .into_iter()
        .filter(|other| *other != path)
        .map(|other| (read_metadata(&other).map_or(0, |m| m.sequence), other))
        .collect();
    let entry = Entry {
        fingerprint: &fingerprint,
        sequence: others
            .iter()
            .map(|(sequence, _)| *sequence)
            .max()
            .unwrap_or(0)
            .saturating_add(1),
        first_seen_at: DateTime::<Utc>::from(now).to_rfc3339_opts(SecondsFormat::Secs, true),
        catplay_version: env!("CARGO_PKG_VERSION"),
        capabilities,
    };
    let json = serde_json::to_vec(&entry)?;
    if json.len() > MAX_ENTRY_BYTES {
        return Err(io::Error::other("entry exceeds the size limit"));
    }

    // Make room first, so that a full volume can still take the new entry.
    evict(others, MAX_ENTRIES - 1)?;
    write_atomic(&dir, &path, &json)?;
    Ok(Outcome::New)
}

/// Lists entry files and removes temporary files left by a power cut.
fn scan(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut entries = Vec::new();
    for item in fs::read_dir(dir)? {
        let path = item?.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.ends_with(".tmp") {
            let _ = fs::remove_file(&path);
        } else if name
            .strip_suffix(".json")
            .is_some_and(|stem| stem.len() == 64 && stem.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            entries.push(path);
        }
    }
    Ok(entries)
}

/// Removes the oldest written entries; damaged ones (sequence 0) go first.
fn evict(mut entries: Vec<(u64, PathBuf)>, keep: usize) -> io::Result<()> {
    entries.sort();
    let excess = entries.len().saturating_sub(keep);
    for (_, path) in entries.into_iter().take(excess) {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn read_metadata(path: &Path) -> Option<Metadata> {
    // Refuse symlinks and FIFOs, which could block or point elsewhere.
    if !fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(MAX_ENTRY_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_ENTRY_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn write_atomic(dir: &Path, path: &Path, content: &[u8]) -> io::Result<()> {
    let temp = path.with_extension("tmp");
    // `scan` removed stale temporaries and the writer lock excludes other threads.
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(content)?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        File::open(dir)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use catplay_carplay::msg::{AudioFormat, AudioFormatStruct, SafeArea};
    use std::time::{Duration, UNIX_EPOCH};

    /// Consumer page, one application collection, report 1 with 8 one-bit inputs.
    const DESCRIPTOR: &[u8] = &[
        0x05, 0x0c, 0x09, 0x01, 0xa1, 0x01, 0x85, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0xc0,
    ];

    struct Dir(PathBuf);
    impl Dir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!("catplay-hu-inventory-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn entries(&self) -> Vec<String> {
            let mut all: Vec<String> = fs::read_dir(self.0.join(DIRECTORY))
                .unwrap()
                .map(|e| fs::read_to_string(e.unwrap().path()).unwrap())
                .collect();
            all.sort();
            all
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn car() -> InfoMessageResponse {
        InfoMessageResponse {
            displays: vec![Display {
                uuid: "SECRET-DISPLAY-UUID".into(),
                uid: Some("SECRET-UID".into()),
                properties: Some(vec!["SECRET-PROPERTY".into()]),
                initial_url: Some("SECRET-URL".into()),
                edid: Some(b"SECRET-EDID".to_vec().into()),
                width_pixels: 800,
                height_pixels: 480,
                width_physical: 145,
                height_physical: 87,
                max_fps: Some(60),
                features: DisplayFeature::HIGHFI_TOUCH,
                ..Default::default()
            }],
            hid_devices: vec![HidDevice {
                display_uuid: "SECRET-DISPLAY-UUID".into(),
                uuid: "SECRET-HID-UUID".into(),
                name: "SECRET-HID-NAME".into(),
                hid_country_code: None,
                hid_descriptor: DESCRIPTOR.to_vec().into(),
                hid_product_id: Some(0xbeef),
                hid_vendor_id: Some(0xdead),
            }],
            device_id: "AA:BB:CC:DD:EE:FF".into(),
            bluetooth_ids: vec!["11:22:33:44:55:66".into()],
            name: "SECRET-CAR-NAME".into(),
            manufacturer: "SECRET-MAKE".into(),
            model: "SECRET-MODEL".into(),
            firmware_revision: "SECRET-FIRMWARE".into(),
            hardware_revision: "SECRET-HARDWARE".into(),
            source_version: "SECRET-SOURCE".into(),
            os_info: Some("SECRET-OS".into()),
            oem_icon_label: Some("SECRET-LABEL".into()),
            ..Default::default()
        }
    }

    fn save(dir: &Dir, car: &InfoMessageResponse, at: u64) -> Outcome {
        let capabilities = Capabilities::from_car_info(car, &[]);
        record(&dir.0, &capabilities, UNIX_EPOCH + Duration::from_secs(at)).unwrap()
    }

    fn metadata(json: &str) -> Metadata {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn identical_car_is_written_once_whatever_the_clock_says() {
        let dir = Dir::new("dedup");
        assert_eq!(save(&dir, &car(), 1000), Outcome::New);
        let path = scan(&dir.0.join(DIRECTORY)).unwrap().remove(0);
        let first = dir.entries();
        let written = fs::metadata(&path).unwrap().modified().unwrap();
        // Per-boot identifiers do not make a new car.
        let mut again = car();
        again.displays[0].uuid = "other".into();
        again.hid_devices[0].display_uuid = "other".into();
        again.hid_devices[0].uuid = "other".into();
        for clock in [1000, 5, u64::from(u32::MAX)] {
            assert_eq!(save(&dir, &again, clock), Outcome::Unchanged);
        }
        assert_eq!(dir.entries(), first);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), written);
        let entry: serde_json::Value = serde_json::from_str(&first[0]).unwrap();
        assert_eq!(entry["first_seen_at"], "1970-01-01T00:16:40Z");
    }

    #[test]
    fn session_state_does_not_make_a_new_entry() {
        let dir = Dir::new("volatile");
        assert_eq!(save(&dir, &car(), 0), Outcome::New);
        let mut later = car();
        later.night_mode = Some(true.into());
        later.limited_ui = true.into();
        later.displays[0].initial_view_area = Some(1);
        later.displays[0].adjacent_view_areas = Some(vec![0]);
        assert_eq!(save(&dir, &later, 1), Outcome::Unchanged);
    }

    #[test]
    fn list_order_does_not_change_the_fingerprint() {
        let mut a = car();
        let mut second = a.hid_devices[0].clone();
        second.hid_descriptor = vec![0x05, 0x01].into();
        a.hid_devices.push(second);
        let mut b = a.clone();
        b.hid_devices.reverse();
        assert_eq!(
            Capabilities::from_car_info(&a, &[ControllerFeature::Hevc, ControllerFeature::AltScreen])
                .fingerprint()
                .unwrap(),
            Capabilities::from_car_info(&b, &[ControllerFeature::AltScreen, ControllerFeature::Hevc])
                .fingerprint()
                .unwrap()
        );
    }

    #[test]
    fn every_capability_change_is_a_new_entry() {
        let fingerprint = |car: &InfoMessageResponse, features: &[ControllerFeature]| {
            Capabilities::from_car_info(car, features)
                .fingerprint()
                .unwrap()
        };
        let mut seen = BTreeSet::from([fingerprint(&car(), &[])]);
        let changes: [fn(&mut InfoMessageResponse); 5] = [
            |c| c.displays[0].width_pixels = 1280,
            |c| c.displays[0].max_fps = Some(30),
            |c| {
                c.displays[0].view_areas = Some(vec![ViewArea {
                    origin_x_pixels: 0,
                    origin_y_pixels: 0,
                    width_pixels: 800,
                    height_pixels: 480,
                    safe_area: Some(SafeArea {
                        origin_x_pixels: 10,
                        origin_y_pixels: 10,
                        width_pixels: 780,
                        height_pixels: 460,
                    }),
                    view_area_status_bar_edge: None,
                    view_area_transition_control: None,
                }])
            },
            // Same report layout, different usage: only the descriptor hash differs.
            |c| {
                let mut bytes = DESCRIPTOR.to_vec();
                bytes[3] = 0x02;
                c.hid_devices[0].hid_descriptor = bytes.into();
            },
            |c| c.hevc_info = Some(Default::default()),
        ];
        for change in changes {
            let mut changed = car();
            change(&mut changed);
            assert!(seen.insert(fingerprint(&changed, &[])));
        }
        for feature in [ControllerFeature::AltScreen, ControllerFeature::Hevc, ControllerFeature::ViewAreas] {
            assert!(seen.insert(fingerprint(&car(), &[feature])));
        }

        let dir = Dir::new("update");
        save(&dir, &car(), 0);
        let mut updated = car();
        updated.displays[0].max_fps = Some(30);
        assert_eq!(save(&dir, &updated, 1), Outcome::New);
        assert_eq!(dir.entries().len(), 2);
    }

    #[test]
    fn hid_descriptor_is_summarized() {
        let entry = hid_entry(&car().hid_devices[0], &car().displays);
        assert_eq!(entry.display, Some(0));
        assert_eq!(entry.applications, [(0x0c, 1)]);
        assert_eq!(entry.usage_pages, [0x0c]);
        assert_eq!((entry.reports[0].kind, entry.reports[0].id, entry.reports[0].bits), ("input", 1, 8));
        assert!(!entry.partial);
        for broken in [&[0x06, 0x01][..], &[0xfe], &[0xc0], &[0xa1, 0x01]] {
            let mut device = car().hid_devices.remove(0);
            device.hid_descriptor = broken.to_vec().into();
            assert!(hid_entry(&device, &[]).partial, "{broken:?}");
        }
    }

    #[test]
    fn private_identifiers_are_not_saved() {
        let dir = Dir::new("redaction");
        save(&dir, &car(), 0);
        let json = dir.entries().remove(0);
        for private in ["SECRET", "AA:BB", "11:22", "beef", "dead", "48879", "57005", "uuid", "name"] {
            assert!(!json.contains(private), "{private} leaked: {json}");
        }
    }

    #[test]
    fn entry_count_is_bounded_and_the_oldest_is_evicted() {
        let dir = Dir::new("capacity");
        let width = |w: usize| {
            let mut car = car();
            car.displays[0].width_pixels = w as u32;
            car
        };
        // A clock that never advances must not confuse the eviction order.
        for w in 0..MAX_ENTRIES + 3 {
            assert_eq!(save(&dir, &width(w), 0), Outcome::New);
        }
        let entries = dir.entries();
        assert_eq!(entries.len(), MAX_ENTRIES);
        let oldest = entries.iter().map(|e| metadata(e).sequence).min().unwrap();
        assert_eq!(oldest, 4);
        // A surviving entry is left alone; an evicted one is new again.
        assert_eq!(save(&dir, &width(MAX_ENTRIES + 2), 0), Outcome::Unchanged);
        assert_eq!(save(&dir, &width(0), 0), Outcome::New);
        assert_eq!(dir.entries().len(), MAX_ENTRIES);
    }

    #[test]
    fn entry_size_is_bounded() {
        let mut big = car();
        let mut descriptor = vec![0x05, 0x0c, 0x75, 0x08, 0x95, 0x01];
        for id in 0..40 {
            descriptor.extend([0x85, id, 0x81, 0x02]);
        }
        big.hid_devices[0].hid_descriptor = descriptor.into();
        big.hid_devices = vec![big.hid_devices[0].clone(); 40];
        // Fill the display and audio lists with their widest values too.
        let rect = SafeArea {
            origin_x_pixels: i32::MIN,
            origin_y_pixels: i32::MIN,
            width_pixels: i32::MIN,
            height_pixels: i32::MIN,
        };
        let area = ViewArea {
            origin_x_pixels: i32::MIN,
            origin_y_pixels: i32::MIN,
            width_pixels: i32::MIN,
            height_pixels: i32::MIN,
            safe_area: Some(rect),
            view_area_status_bar_edge: Some(u64::MAX),
            view_area_transition_control: Some(false.into()),
        };
        big.displays[0].view_areas = Some(vec![area; 40]);
        big.displays[0].adjacent_view_areas = Some(vec![u64::MAX; 40]);
        big.displays = vec![big.displays[0].clone(); 40];
        big.audio_formats = (0..40u64)
            .map(|n| AudioFormatStruct {
                audio_input_formats: Some(AudioFormat::all()),
                audio_output_formats: Some(AudioFormat::from_bits_truncate(n.into())),
                stream_type: Default::default(),
                audio_type: Some(Default::default()),
            })
            .collect();
        let capabilities = Capabilities::from_car_info(&big, &[]);
        assert!(capabilities.truncated);
        assert_eq!(capabilities.hid.len(), MAX_HID_DEVICES);
        assert_eq!(capabilities.hid[0].reports.len(), MAX_HID_REPORTS);

        let dir = Dir::new("size");
        save(&dir, &big, 0);
        let len = dir.entries()[0].len();
        eprintln!("worst-case entry: {len} bytes");
        assert!(len <= MAX_ENTRY_BYTES);
        assert_eq!(MAX_ENTRIES * MAX_ENTRY_BYTES, 640 * 1024);
    }

    #[test]
    fn corrupt_and_stale_files_are_recovered() {
        let dir = Dir::new("corrupt");
        save(&dir, &car(), 0);
        let path = scan(&dir.0.join(DIRECTORY)).unwrap().remove(0);
        for damaged in [b"{not json".to_vec(), vec![b' '; MAX_ENTRY_BYTES + 1]] {
            fs::write(&path, damaged).unwrap();
            fs::write(path.with_extension("tmp"), "power cut").unwrap();
            assert_eq!(save(&dir, &car(), 0), Outcome::New);
            assert_eq!(dir.entries().len(), 1);
            assert_eq!(metadata(&dir.entries()[0]).sequence, 1);
        }
    }

    #[test]
    fn unusable_storage_fails_without_panicking() {
        let dir = Dir::new("unusable");
        let capabilities = Capabilities::from_car_info(&car(), &[]);
        let missing = dir.0.join("missing");
        assert!(record(&missing, &capabilities, UNIX_EPOCH).is_err());
        assert!(!missing.exists(), "a missing persist_dir is not created");

        // A file where the directory belongs fails even when running as root.
        fs::write(dir.0.join(DIRECTORY), "").unwrap();
        assert!(record(&dir.0, &capabilities, UNIX_EPOCH).is_err());
        record_in_background(Some(&dir.0), &car(), &[])
            .unwrap()
            .join()
            .unwrap();
        assert!(record_in_background(None, &car(), &[]).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn read_only_directory_fails_safely() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions. Root ignores permission bits.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = Dir::new("read-only");
        fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o500)).unwrap();
        let capabilities = Capabilities::from_car_info(&car(), &[]);
        assert!(record(&dir.0, &capabilities, UNIX_EPOCH).is_err());
        fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o700)).unwrap();
    }
}
