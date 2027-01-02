//! Optional, read-only status/event/head-unit/audio cross-process file handoff.
//!
//! NO background task, listener, filesystem modification or runtime startup is
//! performed by linking this module. A future reviewed integration owner must
//! explicitly create the private tmpfs directory and call `publish_once`.
//! Browser clients should only read through a separate validated HTTP endpoint.
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant, SystemTime},
};

use catplay_bt::BtMetricsSnapshot;
use catplay_carplay::{
    album_art::{AlbumArtSnapshot, MAX_ARTWORK_BYTES, MIME_JPEG, MIME_PNG},
    now_playing::MAX_JSON_BYTES,
    unknown_protocol::{self, UnknownProtocolCaptureSnapshot, UnknownProtocolEntry, UnknownProtocolSnapshot},
};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;

use crate::now_playing_source::{AlbumArtHub, NowPlayingHub};
use crate::status::{Freshness, StatusEncodeError, StatusReader};

pub const STATUS_FILENAME: &str = "status-v1.json";
pub const EVENTS_FILENAME: &str = "events-v1.json";
pub const HEADUNIT_FILENAME: &str = "headunit-v1.json";
pub const AUDIO_FILENAME: &str = "audio-v1.json";
pub const AUDIO_PIPELINE_FILENAME: &str = "audio-pipeline-v1.json";
pub const SYSTEM_FILENAME: &str = "system-v1.json";
pub const BT_METRICS_FILENAME: &str = "bt-metrics-v1.json";
pub const UNKNOWN_PROTOCOL_FILENAME: &str = "unknown-protocol-v1.json";
/// Written only while `CATPLAY_NOW_PLAYING=1` supplies metadata. Holds private track text.
pub const NOW_PLAYING_FILENAME: &str = "now-playing-v1.json";
/// Private album-art metadata and raw bytes, written only while both
/// `CATPLAY_PRIVATE_SNAPSHOT_EXPORT=1` and `CATPLAY_NOW_PLAYING=1` supply
/// validated artwork.
pub const ALBUM_ART_METADATA_FILENAME: &str = "album-art-v1.json";
pub const ALBUM_ART_BIN_FILENAME: &str = "album-art-v1.bin";
pub const MAX_ALBUM_ART_METADATA_BYTES: usize = 1024;
pub const MAX_ALBUM_ART_BYTES: usize = MAX_ARTWORK_BYTES;
pub const MAX_AUDIO_BYTES: usize = 4096;
pub const MAX_SYSTEM_BYTES: usize = 2048;
pub const MAX_BT_METRICS_BYTES: usize = 4096;
pub const MAX_UNKNOWN_PROTOCOL_BYTES: usize = 16 * 1024;
pub const MAX_STATUS_BYTES: usize = 16 * 1024;
pub const MAX_HEADUNIT_BYTES: usize = 16 * 1024;
pub const SNAPSHOT_PERIOD: Duration = Duration::from_secs(5);
const PUBLISHER_LOCK: &str = ".publisher.lock";
static TEMP_COUNTER: Mutex<u64> = Mutex::new(0);

fn next_counter(counter: &Mutex<u64>) -> u64 {
    let mut value = counter.lock().unwrap();
    let current = *value;
    *value = current.wrapping_add(1);
    current
}

fn next_temp_counter() -> u64 {
    next_counter(&TEMP_COUNTER)
}

#[cfg(test)]
fn current_temp_counter() -> u64 {
    *TEMP_COUNTER.lock().unwrap()
}

#[derive(Debug, thiserror::Error)]
pub enum StatusExportError {
    #[error("unsafe or missing private status directory")]
    UnsafeDirectory,
    #[error("another snapshot producer already owns this directory")]
    ConcurrentProducer,
    #[error("status source is stale")]
    Stale,
    #[error("session-scoped observation is missing or no longer current")]
    Unavailable,
    #[error("snapshot exceeds its wire size limit")]
    TooLarge,
    #[error("album artwork bytes or MIME type are invalid")]
    InvalidArtwork,
    #[error("status encode failed")]
    Encode(#[from] StatusEncodeError),
    #[error("status file operation failed")]
    Io(#[from] std::io::Error),
}

/// Enforces a private directory owned by our current process UID. This is a
/// defence-in-depth precondition; the firmware integrator must also use a
/// trusted, fixed directory without attacker-writable ancestor components.
fn private_dir(path: &Path) -> Result<(), StatusExportError> {
    if !path.is_absolute() {
        return Err(StatusExportError::UnsafeDirectory);
    }
    let meta = fs::symlink_metadata(path).map_err(|_| StatusExportError::UnsafeDirectory)?;
    if !meta.file_type().is_dir() || meta.mode() & 0o7777 != 0o700 || meta.uid() != unsafe { libc::geteuid() } {
        return Err(StatusExportError::UnsafeDirectory);
    }
    Ok(())
}

/// Atomically replace a validated JSON snapshot with a private regular
/// inode. An existing symlink is replaced, never followed. Only use with a
/// trusted, privately owned directory chosen by the integrating supervisor.
fn publish_bytes(dir: &Path, name: &str, body: &[u8], limit: usize) -> Result<usize, StatusExportError> {
    private_dir(dir)?;
    if body.len() > limit {
        return Err(StatusExportError::TooLarge);
    }
    let count = next_temp_counter();
    let temporary = dir.join(format!(".{name}.tmp-{}-{count}", std::process::id()));
    let destination = dir.join(name);
    let result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(body)?;
        file.flush()?;
        drop(file);
        fs::rename(&temporary, destination)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result?;
    Ok(body.len())
}

/// Remove outdated session/event data on stale producer or car disconnect.
/// Preserving a previous valid file could make the HTTP reader return stale
/// car data, even when no matching live session exists.
fn invalidate(dir: &Path, name: &str) -> Result<(), StatusExportError> {
    private_dir(dir)?;
    match fs::remove_file(dir.join(name)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(StatusExportError::Io(e)),
    }
}

/// Owns a *capability to export* existing redacted status, not to modify the
/// CatPlay engine. Neither constructor nor Drop changes the filesystem.
pub struct StatusFileExporter {
    reader: StatusReader,
    dir: PathBuf,
    max_age: Duration,
}

impl StatusFileExporter {
    pub fn new(reader: StatusReader, private_directory: impl AsRef<Path>, max_age: Duration) -> Result<Self, StatusExportError> {
        let dir = private_directory.as_ref().to_path_buf();
        private_dir(&dir)?;
        Ok(Self { reader, dir, max_age })
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join(STATUS_FILENAME)
    }
    pub fn invalidate(&self) -> Result<(), StatusExportError> {
        invalidate(&self.dir, STATUS_FILENAME)
    }

    /// Write a complete <=16 KiB snapshot to a unique 0600 temporary file,
    /// then atomically rename in the same directory. Never rewrite the public
    /// inode in-place; concurrent readers get either old or complete new JSON.
    ///
    /// Stale sources fail without rewriting the old snapshot. The future HTTP
    /// reader must reject old `captured_at` timestamps and return 503. This
    /// exporter never changes the source capture time when it polls.
    pub fn publish_once(&self) -> Result<usize, StatusExportError> {
        private_dir(&self.dir)?;
        let read = self.reader.read(self.max_age);
        if read.freshness == Freshness::Stale {
            return Err(StatusExportError::Stale);
        }
        // Typical status is <1 KiB. One modest capacity allocation avoids
        // the geometric-growth allocations of serde_json::to_string();
        // retention/pooling or fixed 16-KiB stack buffers aren't warranted.
        let mut body = Vec::with_capacity(1024);
        read.write_json(&mut body)?;
        publish_bytes(&self.dir, STATUS_FILENAME, &body, MAX_STATUS_BYTES)
    }
}

/// No file is written until the reviewed supervisor explicitly calls
/// `publish_once`; no thread, listener or background timer is started.
pub struct EventsFileExporter {
    reader: StatusReader,
    dir: PathBuf,
    max_age: Duration,
}

impl EventsFileExporter {
    pub fn new(reader: StatusReader, private_directory: impl AsRef<Path>, max_age: Duration) -> Result<Self, StatusExportError> {
        let dir = private_directory.as_ref().to_path_buf();
        private_dir(&dir)?;
        Ok(Self { reader, dir, max_age })
    }
    pub fn path(&self) -> PathBuf {
        self.dir.join(EVENTS_FILENAME)
    }
    pub fn publish_once(&self) -> Result<usize, StatusExportError> {
        private_dir(&self.dir)?;
        let read = self.reader.read_events(self.max_age);
        if read.freshness != Freshness::Fresh {
            invalidate(&self.dir, EVENTS_FILENAME)?;
            return Err(StatusExportError::Stale);
        }
        let mut body = Vec::with_capacity(1024);
        serde_json::to_writer(&mut body, &read.snapshot).map_err(|e| StatusExportError::Encode(StatusEncodeError::Serialize(e)))?;
        publish_bytes(&self.dir, EVENTS_FILENAME, &body, crate::event_history::MAX_EVENT_BYTES)
    }
}

pub struct HeadUnitFileExporter {
    reader: StatusReader,
    dir: PathBuf,
    max_age: Duration,
}

impl HeadUnitFileExporter {
    pub fn new(reader: StatusReader, private_directory: impl AsRef<Path>, max_age: Duration) -> Result<Self, StatusExportError> {
        let dir = private_directory.as_ref().to_path_buf();
        private_dir(&dir)?;
        Ok(Self { reader, dir, max_age })
    }
    pub fn path(&self) -> PathBuf {
        self.dir.join(HEADUNIT_FILENAME)
    }
    pub fn publish_once(&self) -> Result<usize, StatusExportError> {
        private_dir(&self.dir)?;
        let Some(read) = self.reader.read_headunit(self.max_age) else {
            invalidate(&self.dir, HEADUNIT_FILENAME)?;
            return Err(StatusExportError::Unavailable);
        };
        if read.freshness != Freshness::Fresh {
            invalidate(&self.dir, HEADUNIT_FILENAME)?;
            return Err(StatusExportError::Stale);
        }
        let mut body = Vec::with_capacity(1024);
        serde_json::to_writer(&mut body, &read.snapshot).map_err(|e| StatusExportError::Encode(StatusEncodeError::Serialize(e)))?;
        publish_bytes(&self.dir, HEADUNIT_FILENAME, &body, MAX_HEADUNIT_BYTES)
    }
}

/// The audio producer is *not* a decoder or sampler. The reader only exposes
/// the latest session/stream-generation-guarded observed lifecycle state.
/// Missing audio or stale engine heartbeat invalidates the previous file.
pub struct AudioFileExporter {
    reader: StatusReader,
    dir: PathBuf,
    max_age: Duration,
}
impl AudioFileExporter {
    pub fn new(reader: StatusReader, dir: impl AsRef<Path>, max_age: Duration) -> Result<Self, StatusExportError> {
        let dir = dir.as_ref().to_path_buf();
        private_dir(&dir)?;
        Ok(Self { reader, dir, max_age })
    }
    pub fn path(&self) -> PathBuf {
        self.dir.join(AUDIO_FILENAME)
    }
    pub fn publish_once(&self) -> Result<usize, StatusExportError> {
        private_dir(&self.dir)?;
        let Some(read) = self.reader.read_audio(self.max_age) else {
            invalidate(&self.dir, AUDIO_FILENAME)?;
            return Err(StatusExportError::Unavailable);
        };
        if read.freshness != Freshness::Fresh {
            invalidate(&self.dir, AUDIO_FILENAME)?;
            return Err(StatusExportError::Stale);
        }
        let mut body = Vec::with_capacity(320);
        serde_json::to_writer(&mut body, &read.snapshot).map_err(|e| StatusExportError::Encode(StatusEncodeError::Serialize(e)))?;
        publish_bytes(&self.dir, AUDIO_FILENAME, &body, MAX_AUDIO_BYTES)
    }
}

/// Real ring-buffer occupancy sampled by the existing forwarding worker.
/// Unlike audio-v1 lifecycle, a status heartbeat does not refresh this file.
pub struct AudioPipelineFileExporter {
    reader: StatusReader,
    dir: PathBuf,
    max_age: Duration,
}
impl AudioPipelineFileExporter {
    pub fn new(reader: StatusReader, dir: impl AsRef<Path>, max_age: Duration) -> Result<Self, StatusExportError> {
        let dir = dir.as_ref().to_path_buf();
        private_dir(&dir)?;
        Ok(Self { reader, dir, max_age })
    }
    pub fn path(&self) -> PathBuf {
        self.dir.join(AUDIO_PIPELINE_FILENAME)
    }
    pub fn publish_once(&self) -> Result<usize, StatusExportError> {
        private_dir(&self.dir)?;
        let Some(read) = self.reader.read_audio_pipeline(self.max_age) else {
            invalidate(&self.dir, AUDIO_PIPELINE_FILENAME)?;
            return Err(StatusExportError::Unavailable);
        };
        if read.freshness != Freshness::Fresh {
            invalidate(&self.dir, AUDIO_PIPELINE_FILENAME)?;
            return Err(StatusExportError::Stale);
        }
        let mut body = Vec::with_capacity(320);
        serde_json::to_writer(&mut body, &read.snapshot).map_err(|e| StatusExportError::Encode(StatusEncodeError::Serialize(e)))?;
        publish_bytes(&self.dir, AUDIO_PIPELINE_FILENAME, &body, MAX_AUDIO_BYTES)
    }
}

/// Explicit on-demand system diagnostics sample, independent of the strict
/// status-v1 contract. Every publish takes a fresh bounded procfs sample; if a
/// sample cannot be serialized or published, callers invalidate the old file.
pub struct SystemFileExporter {
    dir: PathBuf,
}

impl SystemFileExporter {
    pub fn new(private_directory: impl AsRef<Path>) -> Result<Self, StatusExportError> {
        let dir = private_directory.as_ref().to_path_buf();
        private_dir(&dir)?;
        Ok(Self { dir })
    }
    pub fn path(&self) -> PathBuf {
        self.dir.join(SYSTEM_FILENAME)
    }
    pub fn invalidate(&self) -> Result<(), StatusExportError> {
        invalidate(&self.dir, SYSTEM_FILENAME)
    }
    pub fn publish_once(&self) -> Result<usize, StatusExportError> {
        private_dir(&self.dir)?;
        let body = crate::system_diagnostics::collect()
            .to_json()
            .map_err(|e| StatusExportError::Encode(StatusEncodeError::Serialize(e)))?;
        publish_bytes(&self.dir, SYSTEM_FILENAME, body.as_bytes(), MAX_SYSTEM_BYTES)
    }
}

fn sampled_at() -> String {
    DateTime::<Utc>::from(SystemTime::now()).to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Privacy-safe per-backend Bluetooth metrics snapshot. Only fixed backend
/// discriminator strings and numeric counters/latencies are exported; no MAC
/// addresses, device names, adapter paths or other identifiers.
#[derive(Clone, Debug, Serialize)]
pub struct BtMetricsV1 {
    pub schema_version: u8,
    pub sampled_at: String,
    pub backends: [BtMetricsSnapshot; 2],
}

impl BtMetricsV1 {
    pub fn collect() -> Self {
        Self {
            schema_version: 1,
            sampled_at: sampled_at(),
            backends: catplay_bt::bt_metrics_snapshots(),
        }
    }

    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }
}

/// Bounded unknown-protocol metadata snapshot with optional opt-in raw
/// capture. The `capture` field is omitted entirely unless `collect` observes
/// the explicit `CATPLAY_CAPTURE_UNKNOWNS=1` switch.
#[derive(Clone, Debug, Serialize)]
pub struct UnknownProtocolV1 {
    pub schema_version: u8,
    pub sampled_at: String,
    pub entries: Vec<UnknownProtocolEntry>,
    pub dropped_distinct: u64,
    pub total_observations: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture: Option<UnknownProtocolCaptureSnapshot>,
}

impl UnknownProtocolV1 {
    pub fn from_parts(snapshot: UnknownProtocolSnapshot, capture: Option<UnknownProtocolCaptureSnapshot>, sampled_at: String) -> Self {
        Self {
            schema_version: 1,
            sampled_at,
            entries: snapshot.entries,
            dropped_distinct: snapshot.dropped_distinct,
            total_observations: snapshot.total_observations,
            capture,
        }
    }

    pub fn collect() -> Self {
        let snapshot = unknown_protocol::shared_snapshot();
        let capture = unknown_protocol::capture_enabled_from_env().then(unknown_protocol::shared_capture_snapshot);
        Self::from_parts(snapshot, capture, sampled_at())
    }

    /// Serialize within `limit` bytes. Metadata is already bounded by the
    /// collector caps; if an opt-in capture snapshot would exceed the file
    /// cap, drop trailing capture entries (marking capture as truncated), or
    /// omit capture entirely if even an empty capture object does not fit.
    pub fn to_bounded_json(&self, limit: usize) -> Result<Vec<u8>, StatusExportError> {
        let encode = |doc: &Self| serde_json::to_vec(doc).map_err(|e| StatusExportError::Encode(StatusEncodeError::Serialize(e)));
        let body = encode(self)?;
        if body.len() <= limit {
            return Ok(body);
        }
        let Some(mut capture) = self.capture.clone() else {
            return Err(StatusExportError::TooLarge);
        };
        let base_dropped = capture.dropped_entries;
        let mut removed = 0usize;
        capture.truncated = true;
        while !capture.entries.is_empty() {
            capture.entries.pop();
            removed = removed.saturating_add(1);
            capture.dropped_entries = base_dropped.saturating_add(u64::try_from(removed).unwrap_or(u64::MAX));
            let mut doc = self.clone();
            doc.capture = Some(capture.clone());
            let candidate = encode(&doc)?;
            if candidate.len() <= limit {
                return Ok(candidate);
            }
        }
        let mut doc = self.clone();
        doc.capture = None;
        let candidate = encode(&doc)?;
        if candidate.len() <= limit {
            Ok(candidate)
        } else {
            Err(StatusExportError::TooLarge)
        }
    }
}

/// Explicit on-demand bounded Bluetooth metrics export.
pub struct BtMetricsFileExporter {
    dir: PathBuf,
}

impl BtMetricsFileExporter {
    pub fn new(private_directory: impl AsRef<Path>) -> Result<Self, StatusExportError> {
        let dir = private_directory.as_ref().to_path_buf();
        private_dir(&dir)?;
        Ok(Self { dir })
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join(BT_METRICS_FILENAME)
    }

    pub fn invalidate(&self) -> Result<(), StatusExportError> {
        invalidate(&self.dir, BT_METRICS_FILENAME)
    }

    pub fn publish_once(&self) -> Result<usize, StatusExportError> {
        private_dir(&self.dir)?;
        let body = BtMetricsV1::collect()
            .to_json()
            .map_err(|e| StatusExportError::Encode(StatusEncodeError::Serialize(e)))?;
        publish_bytes(&self.dir, BT_METRICS_FILENAME, body.as_bytes(), MAX_BT_METRICS_BYTES)
    }
}

/// Explicit on-demand bounded unknown-protocol metadata/optional-capture export.
pub struct UnknownProtocolFileExporter {
    dir: PathBuf,
}

impl UnknownProtocolFileExporter {
    pub fn new(private_directory: impl AsRef<Path>) -> Result<Self, StatusExportError> {
        let dir = private_directory.as_ref().to_path_buf();
        private_dir(&dir)?;
        Ok(Self { dir })
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join(UNKNOWN_PROTOCOL_FILENAME)
    }

    pub fn invalidate(&self) -> Result<(), StatusExportError> {
        invalidate(&self.dir, UNKNOWN_PROTOCOL_FILENAME)
    }

    fn publish_document(&self, doc: &UnknownProtocolV1) -> Result<usize, StatusExportError> {
        private_dir(&self.dir)?;
        let body = doc.to_bounded_json(MAX_UNKNOWN_PROTOCOL_BYTES)?;
        publish_bytes(&self.dir, UNKNOWN_PROTOCOL_FILENAME, &body, MAX_UNKNOWN_PROTOCOL_BYTES)
    }

    pub fn publish_once(&self) -> Result<usize, StatusExportError> {
        self.publish_document(&UnknownProtocolV1::collect())
    }
}

/// Exports the current track, or removes the file when nothing is known.
struct NowPlayingFileExporter {
    hub: NowPlayingHub,
    dir: PathBuf,
}

impl NowPlayingFileExporter {
    fn publish_once(&self) -> Result<(), StatusExportError> {
        let snapshot = self.hub.snapshot();
        if snapshot == Default::default() {
            return invalidate(&self.dir, NOW_PLAYING_FILENAME);
        }
        let body = snapshot
            .to_json()
            .map_err(|e| StatusExportError::Encode(StatusEncodeError::Serialize(e)))?;
        publish_bytes(&self.dir, NOW_PLAYING_FILENAME, body.as_bytes(), MAX_JSON_BYTES).map(drop)
    }
}

#[derive(Debug, Serialize)]
struct AlbumArtV1<'a> {
    schema_version: u8,
    sampled_at: String,
    mime: &'a str,
    byte_len: usize,
    transfer_id: u8,
    generation: u64,
    bin_file: &'a str,
}

fn validate_album_art_parts(mime: &str, bytes: &[u8]) -> Result<(), StatusExportError> {
    if bytes.len() > MAX_ALBUM_ART_BYTES {
        return Err(StatusExportError::TooLarge);
    }
    let magic_matches = match mime {
        MIME_JPEG => bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
        MIME_PNG => bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]),
        _ => false,
    };
    if bytes.is_empty() || !magic_matches {
        return Err(StatusExportError::InvalidArtwork);
    }
    Ok(())
}

impl<'a> AlbumArtV1<'a> {
    fn from_snapshot(snapshot: &'a AlbumArtSnapshot) -> Result<Self, StatusExportError> {
        validate_album_art_parts(snapshot.mime(), snapshot.bytes())?;
        Ok(Self {
            schema_version: 1,
            sampled_at: sampled_at(),
            mime: snapshot.mime(),
            byte_len: snapshot.bytes().len(),
            transfer_id: snapshot.transfer_id(),
            generation: snapshot.generation(),
            bin_file: ALBUM_ART_BIN_FILENAME,
        })
    }

    fn to_json(&self) -> Result<Vec<u8>, StatusExportError> {
        let body = serde_json::to_vec(self).map_err(|e| StatusExportError::Encode(StatusEncodeError::Serialize(e)))?;
        if body.len() > MAX_ALBUM_ART_METADATA_BYTES {
            return Err(StatusExportError::TooLarge);
        }
        Ok(body)
    }
}

/// Remove both album-art files, metadata first, so readers never observe a
/// metadata document whose binary is already being replaced or removed.
fn invalidate_album_art(dir: &Path) -> Result<(), StatusExportError> {
    let metadata = invalidate(dir, ALBUM_ART_METADATA_FILENAME);
    let binary = invalidate(dir, ALBUM_ART_BIN_FILENAME);
    metadata.and(binary)
}

fn env_flag_is_one(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| value == "1")
}

fn album_art_export_enabled() -> bool {
    env_flag_is_one("CATPLAY_PRIVATE_SNAPSHOT_EXPORT") && crate::now_playing_source::enabled()
}

#[derive(PartialEq, Eq)]
struct AlbumArtIdentity {
    generation: u64,
    transfer_id: u8,
    mime: &'static str,
    bytes: Vec<u8>,
}

impl AlbumArtIdentity {
    fn from_snapshot(snapshot: &AlbumArtSnapshot) -> Self {
        Self {
            generation: snapshot.generation(),
            transfer_id: snapshot.transfer_id(),
            mime: snapshot.mime(),
            bytes: snapshot.bytes().to_vec(),
        }
    }

    fn matches_snapshot(&self, snapshot: &AlbumArtSnapshot) -> bool {
        self.generation == snapshot.generation()
            && self.transfer_id == snapshot.transfer_id()
            && self.mime == snapshot.mime()
            && self.bytes.as_slice() == snapshot.bytes()
    }
}

/// Exports validated album artwork as a private metadata/binary pair, or
/// removes both files when no artwork is current or publication fails.
struct AlbumArtFileExporter {
    hub: AlbumArtHub,
    dir: PathBuf,
    last_published: Mutex<Option<AlbumArtIdentity>>,
}

impl AlbumArtFileExporter {
    fn last_published_matches(&self, snapshot: &AlbumArtSnapshot) -> bool {
        self.last_published
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .is_some_and(|identity| identity.matches_snapshot(snapshot))
    }

    fn set_last_published(&self, identity: Option<AlbumArtIdentity>) {
        *self
            .last_published
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = identity;
    }

    fn publish_once(&self) -> Result<(), StatusExportError> {
        if !album_art_export_enabled() {
            return Ok(());
        }
        if let Err(err) = private_dir(&self.dir) {
            self.set_last_published(None);
            return Err(err);
        }
        let Some(snapshot) = self.hub.snapshot() else {
            self.set_last_published(None);
            return invalidate_album_art(&self.dir);
        };
        if self.last_published_matches(&snapshot) {
            // Keep the binary inode stable, but refresh metadata so its
            // sampled_at stays within consumers' freshness window.
            let result = self.write_metadata(&snapshot);
            if result.is_err() {
                let _ = invalidate_album_art(&self.dir);
                self.set_last_published(None);
            }
            return result;
        }
        let identity = AlbumArtIdentity::from_snapshot(&snapshot);
        let result = self.publish_snapshot(&snapshot);
        if result.is_err() {
            let _ = invalidate_album_art(&self.dir);
            self.set_last_published(None);
        } else {
            self.set_last_published(Some(identity));
        }
        result
    }

    fn write_metadata(&self, snapshot: &AlbumArtSnapshot) -> Result<(), StatusExportError> {
        let document = AlbumArtV1::from_snapshot(snapshot)?;
        let body = document.to_json()?;
        publish_bytes(&self.dir, ALBUM_ART_METADATA_FILENAME, &body, MAX_ALBUM_ART_METADATA_BYTES).map(drop)
    }

    fn publish_snapshot(&self, snapshot: &AlbumArtSnapshot) -> Result<(), StatusExportError> {
        let document = AlbumArtV1::from_snapshot(snapshot)?;
        let body = document.to_json()?;
        // Drop old metadata before replacing the binary so a reader or crash
        // can never pair old metadata with new bytes. The new metadata appears
        // only after the complete new binary inode is in place.
        invalidate(&self.dir, ALBUM_ART_METADATA_FILENAME)?;
        publish_bytes(&self.dir, ALBUM_ART_BIN_FILENAME, snapshot.bytes(), MAX_ALBUM_ART_BYTES)?;
        publish_bytes(&self.dir, ALBUM_ART_METADATA_FILENAME, &body, MAX_ALBUM_ART_METADATA_BYTES).map(drop)
    }
}

/// An EXPLICIT opt-in, cooperative publisher run by the existing engine
/// reconcile loop. No background thread, listener or directory creation.
/// The file lock prevents overlapping publisher processes from clobbering
/// each other's private snapshots. The lock inode deliberately remains in
/// the trusted directory after shutdown; unlinking could split the lock.
pub struct RuntimeSnapshotPublisher {
    now_playing: NowPlayingFileExporter,
    album_art: AlbumArtFileExporter,
    status: StatusFileExporter,
    events: EventsFileExporter,
    headunit: HeadUnitFileExporter,
    audio: AudioFileExporter,
    audio_pipeline: AudioPipelineFileExporter,
    system: SystemFileExporter,
    bt_metrics: BtMetricsFileExporter,
    unknown_protocol: UnknownProtocolFileExporter,
    _lock: File,
    next_due: Instant,
}

impl RuntimeSnapshotPublisher {
    pub fn new(reader: StatusReader, dir: impl AsRef<Path>, now: Instant) -> Result<Self, StatusExportError> {
        let dir = dir.as_ref();
        private_dir(dir)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(dir.join(PUBLISHER_LOCK))?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o7777 != 0o600 || meta.nlink() != 1 {
            return Err(StatusExportError::UnsafeDirectory);
        }
        // Non-blocking OS flock is released if the producer exits/crashes.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(StatusExportError::ConcurrentProducer);
        }
        let publisher = Self {
            now_playing: NowPlayingFileExporter {
                hub: NowPlayingHub::shared(),
                dir: dir.to_path_buf(),
            },
            album_art: AlbumArtFileExporter {
                hub: AlbumArtHub::shared(),
                dir: dir.to_path_buf(),
                last_published: Mutex::new(None),
            },
            status: StatusFileExporter::new(reader.clone(), dir, SNAPSHOT_PERIOD * 2)?,
            events: EventsFileExporter::new(reader.clone(), dir, SNAPSHOT_PERIOD * 2)?,
            headunit: HeadUnitFileExporter::new(reader.clone(), dir, SNAPSHOT_PERIOD * 2)?,
            audio: AudioFileExporter::new(reader.clone(), dir, SNAPSHOT_PERIOD * 2)?,
            audio_pipeline: AudioPipelineFileExporter::new(reader, dir, SNAPSHOT_PERIOD * 2)?,
            system: SystemFileExporter::new(dir)?,
            bt_metrics: BtMetricsFileExporter::new(dir)?,
            unknown_protocol: UnknownProtocolFileExporter::new(dir)?,
            _lock: file,
            next_due: now,
        };
        // Invalidate all snapshots left by the previous process before the
        // first new publication; a successful lock does NOT imply the old
        // data belongs to this process or car session.
        publisher.remove_snapshots()?;
        Ok(publisher)
    }

    fn remove_snapshots(&self) -> Result<(), StatusExportError> {
        self.status.invalidate()?;
        invalidate(&self.events.dir, EVENTS_FILENAME)?;
        invalidate(&self.headunit.dir, HEADUNIT_FILENAME)?;
        invalidate(&self.audio.dir, AUDIO_FILENAME)?;
        invalidate(&self.audio_pipeline.dir, AUDIO_PIPELINE_FILENAME)?;
        self.system.invalidate()?;
        self.bt_metrics.invalidate()?;
        self.unknown_protocol.invalidate()?;
        invalidate(&self.now_playing.dir, NOW_PLAYING_FILENAME)?;
        invalidate_album_art(&self.album_art.dir)?;
        Ok(())
    }

    /// Returns true only when a due publication cycle ran. A missing car
    /// handshake is normal and removes the old head-unit file.
    pub fn tick(&mut self, now: Instant) -> bool {
        if now < self.next_due {
            return false;
        }
        self.next_due = now + SNAPSHOT_PERIOD;
        if let Err(err) = self.status.publish_once() {
            let _ = self.status.invalidate();
            log::warn!("CatPlay private status export unavailable: {err}");
        }
        if let Err(err) = self.events.publish_once() {
            let _ = invalidate(&self.events.dir, EVENTS_FILENAME);
            log::warn!("CatPlay private event export unavailable: {err}");
        }
        match self.headunit.publish_once() {
            Ok(_) | Err(StatusExportError::Unavailable) => {}
            Err(err) => {
                let _ = invalidate(&self.headunit.dir, HEADUNIT_FILENAME);
                log::warn!("CatPlay private head-unit export unavailable: {err}");
            }
        }
        match self.audio.publish_once() {
            Ok(_) | Err(StatusExportError::Unavailable) => {}
            Err(err) => {
                let _ = invalidate(&self.audio.dir, AUDIO_FILENAME);
                log::warn!("CatPlay private audio observation unavailable: {err}");
            }
        }
        match self.audio_pipeline.publish_once() {
            Ok(_) | Err(StatusExportError::Unavailable) => {}
            Err(err) => {
                let _ = invalidate(&self.audio_pipeline.dir, AUDIO_PIPELINE_FILENAME);
                log::warn!("CatPlay private PCM pipeline observation unavailable: {err}");
            }
        }
        if let Err(err) = self.system.publish_once() {
            let _ = self.system.invalidate();
            log::warn!("CatPlay private system diagnostics export unavailable: {err}");
        }
        if let Err(err) = self.bt_metrics.publish_once() {
            let _ = self.bt_metrics.invalidate();
            log::warn!("CatPlay private Bluetooth metrics export unavailable: {err}");
        }
        if let Err(err) = self.unknown_protocol.publish_once() {
            let _ = self.unknown_protocol.invalidate();
            log::warn!("CatPlay private unknown-protocol export unavailable: {err}");
        }
        if let Err(err) = self.now_playing.publish_once() {
            let _ = invalidate(&self.now_playing.dir, NOW_PLAYING_FILENAME);
            log::warn!("CatPlay private now-playing export unavailable: {err}");
        }
        if let Err(err) = self.album_art.publish_once() {
            let _ = invalidate_album_art(&self.album_art.dir);
            log::warn!("CatPlay private album-art export unavailable: {err}");
        }
        true
    }
}

impl Drop for RuntimeSnapshotPublisher {
    fn drop(&mut self) {
        // Best-effort graceful shutdown: on crash the firmware's independent
        // TTL and BOOTTIME checks remain necessary.
        if let Err(err) = self.remove_snapshots() {
            log::warn!("CatPlay private snapshot cleanup unavailable: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::RuntimeStatus;
    use std::{
        os::unix::fs::{PermissionsExt, symlink},
        sync::Arc,
        thread,
        time::{SystemTime, UNIX_EPOCH},
    };

    struct TestDir(PathBuf);
    impl TestDir {
        fn new() -> Self {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "catplay-status-test-{}-{stamp}-{}",
                std::process::id(),
                next_temp_counter()
            ));
            fs::create_dir(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            Self(dir)
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn engine(dir: &TestDir) -> (RuntimeStatus, StatusFileExporter) {
        let source = RuntimeStatus::new();
        let writer = StatusFileExporter::new(source.reader(), &dir.0, Duration::from_secs(60)).unwrap();
        (source, writer)
    }

    #[test]
    fn temp_counter_advances_and_wraps_like_atomic_fetch_add() {
        let counter = Mutex::new(u64::MAX - 1);
        assert_eq!(next_counter(&counter), u64::MAX - 1);
        assert_eq!(next_counter(&counter), u64::MAX);
        assert_eq!(next_counter(&counter), 0);
        assert_eq!(next_counter(&counter), 1);
        assert_eq!(*counter.lock().unwrap(), 2);
    }

    #[test]
    fn publishes_exact_v1_redacted_json_with_private_mode_and_no_temp_leaks() {
        let dir = TestDir::new();
        let (_source, writer) = engine(&dir);
        let n = writer.publish_once().unwrap();
        let out = writer.path();
        let json = fs::read_to_string(&out).unwrap();
        assert_eq!(json.len(), n);
        assert!(n < 2048);
        let data: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(data["schema_version"], 1);
        assert_eq!(data["source"]["availability"], "unknown");
        assert!(data.get("config").is_none());
        assert!(data.get("wifi_password").is_none());
        assert!(data.get("pairing_pin").is_none());
        assert_eq!(fs::metadata(out).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn refuses_stale_reader_and_does_not_refresh_timestamp() {
        let dir = TestDir::new();
        let source = RuntimeStatus::new();
        let writer = StatusFileExporter::new(source.reader(), &dir.0, Duration::ZERO).unwrap();
        assert!(matches!(writer.publish_once(), Err(StatusExportError::Stale)));
        assert!(!writer.path().exists());
    }

    #[test]
    fn rejects_world_writable_private_directory_and_symlink() {
        let dir = TestDir::new();
        let source = RuntimeStatus::new();
        let link = dir.0.join("link");
        symlink(&dir.0, &link).unwrap();
        assert!(matches!(
            StatusFileExporter::new(source.reader(), &link, Duration::from_secs(60)),
            Err(StatusExportError::UnsafeDirectory)
        ));
        fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(matches!(
            StatusFileExporter::new(source.reader(), &dir.0, Duration::from_secs(60)),
            Err(StatusExportError::UnsafeDirectory)
        ));
        fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o700)).unwrap();
        let writer = StatusFileExporter::new(source.reader(), &dir.0, Duration::from_secs(60)).unwrap();
        fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(matches!(writer.publish_once(), Err(StatusExportError::UnsafeDirectory)));
    }

    #[test]
    fn replacing_a_symlink_destination_does_not_write_through_it() {
        let dir = TestDir::new();
        let (_source, writer) = engine(&dir);
        let sentinel = dir.0.join("sentinel");
        fs::write(&sentinel, b"unchanged").unwrap();
        symlink(&sentinel, writer.path()).unwrap();
        writer.publish_once().unwrap();
        assert_eq!(fs::read(&sentinel).unwrap(), b"unchanged");
        assert!(
            fs::symlink_metadata(writer.path())
                .unwrap()
                .file_type()
                .is_file()
        );
    }

    #[test]
    fn repeated_atomic_replacement_never_exposes_partial_json() {
        let dir = TestDir::new();
        let (_source, writer) = engine(&dir);
        writer.publish_once().unwrap();
        let path = writer.path();
        let reader = thread::spawn(move || {
            for _ in 0..200 {
                let data = fs::read_to_string(&path).unwrap();
                let snapshot: serde_json::Value = serde_json::from_str(&data).unwrap();
                assert_eq!(snapshot["schema_version"], 1);
            }
        });
        let writer = Arc::new(writer);
        let a = {
            let writer = writer.clone();
            thread::spawn(move || {
                for _ in 0..80 {
                    writer.publish_once().unwrap();
                }
            })
        };
        let b = {
            let writer = writer.clone();
            thread::spawn(move || {
                for _ in 0..80 {
                    writer.publish_once().unwrap();
                }
            })
        };
        a.join().unwrap();
        b.join().unwrap();
        reader.join().unwrap();
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }
    #[test]
    fn events_export_is_private_bounded_and_invalidated_when_source_stale() {
        use crate::status::LinkState;
        let dir = TestDir::new();
        let source = RuntimeStatus::new();
        let publisher = source.publisher();
        let reader = source.reader();
        let writer = EventsFileExporter::new(reader.clone(), &dir.0, Duration::from_secs(60)).unwrap();
        publisher.transport(LinkState::Connecting, true, false);
        publisher.transport(LinkState::Connected, true, false);
        let bytes = writer.publish_once().unwrap();
        assert!(bytes < 4096);
        let data: serde_json::Value = serde_json::from_slice(&fs::read(writer.path()).unwrap()).unwrap();
        assert_eq!(data["schema_version"], 1);
        assert_eq!(data["truncated"], false);
        assert_eq!(data["events"][0]["source"], "usb");
        assert_eq!(data["events"][0]["state"], "connecting");
        assert!(
            data["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|ev| ev["source"] == "usb" && ev["state"] == "connected")
        );
        assert!(data.to_string().len() <= crate::event_history::MAX_EVENT_BYTES);
        assert!(!data.to_string().contains("SENSITIVE"));
        assert_eq!(fs::metadata(writer.path()).unwrap().permissions().mode() & 0o777, 0o600);
        let stale = EventsFileExporter::new(reader, &dir.0, Duration::ZERO).unwrap();
        assert!(matches!(stale.publish_once(), Err(StatusExportError::Stale)));
        assert!(!stale.path().exists(), "expired events must not remain available as fresh");
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);
    }

    #[test]
    fn headunit_snapshot_is_session_scoped_and_old_inodes_are_invalidated() {
        use crate::status::Dimensions;
        use catplay_carplay::msg::{ControllerFeature, InfoMessageResponse};
        let dir = TestDir::new();
        let source = RuntimeStatus::new();
        let reader = source.reader();
        let writer = HeadUnitFileExporter::new(reader, &dir.0, Duration::from_secs(60)).unwrap();
        assert!(matches!(writer.publish_once(), Err(StatusExportError::Unavailable)));
        let session = source
            .publisher()
            .car_connected(Dimensions::default(), false);
        session.observe_headunit(&InfoMessageResponse::default(), &[ControllerFeature::Hevc]);
        writer.publish_once().unwrap();
        let data: serde_json::Value = serde_json::from_slice(&fs::read(writer.path()).unwrap()).unwrap();
        assert_eq!(data["schema_version"], 1);
        assert_eq!(data["car_enabled"]["hevc"], true);
        assert!(data["phone_negotiated"].is_null());
        assert!(data.get("device_id").is_none());
        assert_eq!(fs::metadata(writer.path()).unwrap().permissions().mode() & 0o777, 0o600);
        drop(session); // guarded generation clears private car /info.
        assert!(matches!(writer.publish_once(), Err(StatusExportError::Unavailable)));
        assert!(!writer.path().exists(), "disconnected car information must be removed");
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);
    }

    #[test]
    fn new_file_exporters_reject_unsafe_dirs_and_never_follow_existing_symlinks() {
        let dir = TestDir::new();
        let source = RuntimeStatus::new();
        let target = dir.0.join("sentinel");
        fs::write(&target, b"unchanged").unwrap();
        let writer = EventsFileExporter::new(source.reader(), &dir.0, Duration::from_secs(60)).unwrap();
        symlink(&target, writer.path()).unwrap();
        writer.publish_once().unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"unchanged");
        assert!(
            fs::symlink_metadata(writer.path())
                .unwrap()
                .file_type()
                .is_file()
        );
        fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(matches!(writer.publish_once(), Err(StatusExportError::UnsafeDirectory)));
        assert!(matches!(
            HeadUnitFileExporter::new(source.reader(), &dir.0, Duration::from_secs(60)),
            Err(StatusExportError::UnsafeDirectory)
        ));
    }
    #[test]
    fn private_directory_requires_exact_0700_without_sticky_bits() {
        let dir = TestDir::new();
        let source = RuntimeStatus::new();
        fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o1700)).unwrap();
        assert!(matches!(
            EventsFileExporter::new(source.reader(), &dir.0, Duration::from_secs(60)),
            Err(StatusExportError::UnsafeDirectory)
        ));
        fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(EventsFileExporter::new(source.reader(), &dir.0, Duration::from_secs(60)).is_ok());
    }
    #[test]
    fn reconcile_publisher_writes_only_when_due_and_cleans_up() {
        use crate::status::LinkState;
        let dir = TestDir::new();
        let source = RuntimeStatus::new();
        source
            .publisher()
            .transport(LinkState::Connected, true, false);
        let now = Instant::now();
        let mut worker = RuntimeSnapshotPublisher::new(source.reader(), &dir.0, now).unwrap();
        let status = dir.0.join(STATUS_FILENAME);
        let events = dir.0.join(EVENTS_FILENAME);
        let headunit = dir.0.join(HEADUNIT_FILENAME);
        let system = dir.0.join(SYSTEM_FILENAME);
        let bt_metrics = dir.0.join(BT_METRICS_FILENAME);
        let unknown_protocol = dir.0.join(UNKNOWN_PROTOCOL_FILENAME);
        assert!(!status.exists());
        assert!(!events.exists());
        assert!(!headunit.exists());
        assert!(!system.exists());
        assert!(!bt_metrics.exists());
        assert!(!unknown_protocol.exists());
        assert!(worker.tick(now));
        for path in [&status, &events, &system, &bt_metrics, &unknown_protocol] {
            assert!(path.exists());
            assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert!(!headunit.exists());
        let before = fs::metadata(&status).unwrap().modified().unwrap();
        let system_before = fs::metadata(&system).unwrap().modified().unwrap();
        assert!(!worker.tick(now + Duration::from_secs(4)));
        assert_eq!(fs::metadata(&status).unwrap().modified().unwrap(), before);
        assert_eq!(fs::metadata(&system).unwrap().modified().unwrap(), system_before);
        source.heartbeat();
        assert!(worker.tick(now + SNAPSHOT_PERIOD));
        drop(worker);
        assert!(!status.exists());
        assert!(!events.exists());
        assert!(!headunit.exists());
        assert!(!system.exists());
        assert!(!bt_metrics.exists());
        assert!(!unknown_protocol.exists());
        assert!(dir.0.join(PUBLISHER_LOCK).exists(), "lock inode must persist");
    }

    #[test]
    fn publisher_owns_single_lease_and_invalidates_previous_run_files() {
        let dir = TestDir::new();
        for name in [
            STATUS_FILENAME,
            EVENTS_FILENAME,
            HEADUNIT_FILENAME,
            SYSTEM_FILENAME,
            BT_METRICS_FILENAME,
            UNKNOWN_PROTOCOL_FILENAME,
        ] {
            fs::write(dir.0.join(name), b"old source data").unwrap();
        }
        let source = RuntimeStatus::new();
        let now = Instant::now();
        let first = RuntimeSnapshotPublisher::new(source.reader(), &dir.0, now).unwrap();
        for name in [
            STATUS_FILENAME,
            EVENTS_FILENAME,
            HEADUNIT_FILENAME,
            SYSTEM_FILENAME,
            BT_METRICS_FILENAME,
            UNKNOWN_PROTOCOL_FILENAME,
        ] {
            assert!(!dir.0.join(name).exists(), "old process data must be cleared");
        }
        assert!(matches!(
            RuntimeSnapshotPublisher::new(source.reader(), &dir.0, now),
            Err(StatusExportError::ConcurrentProducer)
        ));
        drop(first);
        assert!(RuntimeSnapshotPublisher::new(source.reader(), &dir.0, now).is_ok());
    }

    #[test]
    fn publisher_rejects_missing_public_and_symlinked_lease_directories() {
        let dir = TestDir::new();
        let source = RuntimeStatus::new();
        let now = Instant::now();
        assert!(matches!(
            RuntimeSnapshotPublisher::new(source.reader(), dir.0.join("missing"), now),
            Err(StatusExportError::UnsafeDirectory)
        ));
        fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(
            RuntimeSnapshotPublisher::new(source.reader(), &dir.0, now),
            Err(StatusExportError::UnsafeDirectory)
        ));
        fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o700)).unwrap();
        let sentinel = dir.0.join("sentinel");
        fs::write(&sentinel, b"keep me").unwrap();
        symlink(&sentinel, dir.0.join(PUBLISHER_LOCK)).unwrap();
        assert!(RuntimeSnapshotPublisher::new(source.reader(), &dir.0, now).is_err());
        assert_eq!(fs::read(sentinel).unwrap(), b"keep me");
    }

    #[test]
    fn publisher_refresh_removes_headunit_file_after_session_ends() {
        use crate::status::Dimensions;
        use catplay_carplay::msg::{ControllerFeature, InfoMessageResponse};
        let dir = TestDir::new();
        let source = RuntimeStatus::new();
        let now = Instant::now();
        let session = source
            .publisher()
            .car_connected(Dimensions::default(), false);
        session.observe_headunit(&InfoMessageResponse::default(), &[ControllerFeature::Hevc]);
        let mut worker = RuntimeSnapshotPublisher::new(source.reader(), &dir.0, now).unwrap();
        assert!(worker.tick(now));
        let path = dir.0.join(HEADUNIT_FILENAME);
        assert!(path.exists());
        drop(session);
        source.heartbeat();
        assert!(!worker.tick(now + Duration::from_secs(1)));
        assert!(path.exists(), "old file remains until next 5s poll or 60s server TTL");
        assert!(worker.tick(now + SNAPSHOT_PERIOD));
        assert!(!path.exists(), "next due poll removes previous car capabilities");
    }
    #[test]
    fn audio_export_is_private_actual_negotiated_and_invalidated_on_disconnect() {
        let dir = TestDir::new();
        let runtime = RuntimeStatus::new();
        let reader = runtime.reader();
        let exporter = AudioFileExporter::new(reader, &dir.0, Duration::from_secs(60)).unwrap();
        assert!(matches!(exporter.publish_once(), Err(StatusExportError::Unavailable)));
        let car = runtime
            .publisher()
            .car_connected(crate::status::Dimensions::default(), false);
        let handle = car.begin_audio().unwrap();
        handle.configured(48_000, 2);
        handle.started();
        let bytes = exporter.publish_once().unwrap();
        assert!(bytes < MAX_AUDIO_BYTES);
        assert_eq!(fs::metadata(exporter.path()).unwrap().permissions().mode() & 0o777, 0o600);
        let doc: serde_json::Value = serde_json::from_slice(&fs::read(exporter.path()).unwrap()).unwrap();
        assert_eq!(doc["schema_version"], 1);
        assert_eq!(doc["stream"], "active");
        assert_eq!(doc["output_route"], "headunit");
        assert_eq!(doc["sample_rate_hz"], 48000);
        assert_eq!(doc["channels"], 2);
        for name in ["input_route", "ducking"] {
            assert_eq!(doc[name], "unknown");
        }
        for name in ["buffer_ms", "underruns", "overruns"] {
            assert!(doc[name].is_null());
        }
        assert!(doc.get("phone_name").is_none() && doc.get("device_id").is_none());
        car.phone_disconnected();
        assert!(matches!(exporter.publish_once(), Err(StatusExportError::Unavailable)));
        assert!(!exporter.path().exists());
        drop(handle);
    }

    #[test]
    fn runtime_audio_invalidation_clears_previous_process_and_reconcile_stop() {
        let dir = TestDir::new();
        let runtime = RuntimeStatus::new();
        let reader = runtime.reader();
        let car = runtime
            .publisher()
            .car_connected(crate::status::Dimensions::default(), false);
        let handle = car.begin_audio().unwrap();
        handle.configured(44_100, 2);
        let now = Instant::now();
        fs::write(dir.0.join(AUDIO_FILENAME), b"old source bytes").unwrap();
        let mut publisher = RuntimeSnapshotPublisher::new(reader, &dir.0, now).unwrap();
        assert!(
            !dir.0.join(AUDIO_FILENAME).exists(),
            "takeover must invalidate previous process file"
        );
        assert!(publisher.tick(now));
        let data: serde_json::Value = serde_json::from_slice(&fs::read(dir.0.join(AUDIO_FILENAME)).unwrap()).unwrap();
        assert_eq!(data["sample_rate_hz"], 44100);
        assert_eq!(data["stream"], "starting");
        drop(handle);
        runtime.heartbeat();
        assert!(publisher.tick(now + SNAPSHOT_PERIOD));
        assert!(
            !dir.0.join(AUDIO_FILENAME).exists(),
            "last player release must invalidate by next tick"
        );
        drop(publisher);
        assert!(!dir.0.join(AUDIO_FILENAME).exists());
    }

    #[test]
    fn audio_file_export_rejects_public_directory_and_symlink_file_target() {
        let dir = TestDir::new();
        let runtime = RuntimeStatus::new();
        let car = runtime
            .publisher()
            .car_connected(crate::status::Dimensions::default(), false);
        let audio = car.begin_audio().unwrap();
        audio.configured(48_000, 2);
        let exporter = AudioFileExporter::new(runtime.reader(), &dir.0, Duration::from_secs(60)).unwrap();
        let sentinel = dir.0.join("external-data");
        fs::write(&sentinel, b"not overwritten").unwrap();
        symlink(&sentinel, exporter.path()).unwrap();
        exporter.publish_once().unwrap();
        assert_eq!(fs::read(&sentinel).unwrap(), b"not overwritten");
        assert!(
            fs::symlink_metadata(exporter.path())
                .unwrap()
                .file_type()
                .is_file()
        );
        fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(exporter.publish_once(), Err(StatusExportError::UnsafeDirectory)));
    }
    #[test]
    fn audio_pipeline_private_file_is_actual_queued_data_and_stale_clears() {
        let dir = TestDir::new();
        let runtime = RuntimeStatus::new();
        let reader = runtime.reader();
        let exporter = AudioPipelineFileExporter::new(reader, &dir.0, Duration::from_secs(60)).unwrap();
        assert!(matches!(exporter.publish_once(), Err(StatusExportError::Unavailable)));
        let car = runtime
            .publisher()
            .car_connected(crate::status::Dimensions::default(), false);
        let audio = car.begin_audio().unwrap();
        audio.configured(48000, 2);
        audio.observe_pipeline(crate::audio_pipeline::QueueObservation {
            source_queued: 1920,
            output_queued: 960,
            source_capacity: 9600,
            output_capacity: 4800,
            source_overflow: 24,
            output_overflow: 0,
            transferred: 960,
            ready: true,
        });
        let count = exporter.publish_once().unwrap();
        assert!(count < MAX_AUDIO_BYTES);
        assert_eq!(fs::metadata(exporter.path()).unwrap().permissions().mode() & 0o777, 0o600);
        let doc: serde_json::Value = serde_json::from_slice(&fs::read(exporter.path()).unwrap()).unwrap();
        assert_eq!(doc["source_queued_ms"], 20);
        assert_eq!(doc["output_queued_ms"], 10);
        assert_eq!(doc["source_overflow_samples"], 24);
        assert_eq!(doc["transferred_timeline_samples"], 960);
        assert!(doc.get("microphone").is_none() && doc.get("audio_payload").is_none());
        audio.stopped();
        assert!(matches!(exporter.publish_once(), Err(StatusExportError::Unavailable)));
        assert!(!exporter.path().exists());
    }

    #[test]
    fn pipeline_takeover_invalidates_previous_file_even_when_no_observation() {
        let dir = TestDir::new();
        let runtime = RuntimeStatus::new();
        fs::write(dir.0.join(AUDIO_PIPELINE_FILENAME), b"stale previous car").unwrap();
        let now = Instant::now();
        let mut publisher = RuntimeSnapshotPublisher::new(runtime.reader(), &dir.0, now).unwrap();
        assert!(!dir.0.join(AUDIO_PIPELINE_FILENAME).exists());
        assert!(publisher.tick(now));
        assert!(!dir.0.join(AUDIO_PIPELINE_FILENAME).exists());
        drop(publisher);
        assert!(!dir.0.join(AUDIO_PIPELINE_FILENAME).exists());
    }

    #[test]
    fn system_export_is_private_bounded_and_exact_v1_schema() {
        let dir = TestDir::new();
        let exporter = SystemFileExporter::new(&dir.0).unwrap();
        let bytes = exporter.publish_once().unwrap();
        assert!(bytes > 0 && bytes <= MAX_SYSTEM_BYTES);
        let path = exporter.path();
        assert_eq!(path, dir.0.join("system-v1.json"));
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let json = fs::read_to_string(&path).unwrap();
        assert_eq!(json.len(), bytes);
        assert!(json.len() <= MAX_SYSTEM_BYTES);
        let doc: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(doc["schema_version"], 1);
        assert!(doc["sampled_at"].is_string());
        let mut keys: Vec<&str> = doc
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "load_1",
                "load_15",
                "load_5",
                "mem_available_bytes",
                "mem_total_bytes",
                "process_rss_bytes",
                "process_rss_peak_bytes",
                "sampled_at",
                "schema_version",
                "swap_free_bytes",
                "swap_total_bytes",
                "uptime_seconds",
            ]
        );
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn system_export_replaces_symlink_atomically_and_rejects_public_directory() {
        let dir = TestDir::new();
        let exporter = SystemFileExporter::new(&dir.0).unwrap();
        let sentinel = dir.0.join("sentinel");
        fs::write(&sentinel, b"unchanged").unwrap();
        symlink(&sentinel, exporter.path()).unwrap();
        exporter.publish_once().unwrap();
        assert_eq!(fs::read(&sentinel).unwrap(), b"unchanged");
        assert!(
            fs::symlink_metadata(exporter.path())
                .unwrap()
                .file_type()
                .is_file()
        );
        let first_inode = fs::metadata(exporter.path()).unwrap().ino();
        exporter.publish_once().unwrap();
        assert_ne!(fs::metadata(exporter.path()).unwrap().ino(), first_inode);
        let doc: serde_json::Value = serde_json::from_slice(&fs::read(exporter.path()).unwrap()).unwrap();
        assert_eq!(doc["schema_version"], 1);
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 2);
        fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(matches!(exporter.publish_once(), Err(StatusExportError::UnsafeDirectory)));
    }

    #[test]
    fn system_publish_error_invalidates_previous_file() {
        let dir = TestDir::new();
        let source = RuntimeStatus::new();
        let now = Instant::now();
        let mut publisher = RuntimeSnapshotPublisher::new(source.reader(), &dir.0, now).unwrap();
        let system = dir.0.join(SYSTEM_FILENAME);
        fs::write(&system, b"old system snapshot").unwrap();
        // Force the next temporary-file creations to collide with existing
        // entries while the private directory itself stays valid. Covers the
        // publisher error path without altering the exporter API.
        let start = current_temp_counter();
        for count in start..start + 2048 {
            fs::write(
                dir.0
                    .join(format!(".{SYSTEM_FILENAME}.tmp-{}-{count}", std::process::id())),
                b"collision",
            )
            .unwrap();
        }
        assert!(publisher.tick(now));
        assert!(!system.exists(), "failed system export must invalidate old file");
    }

    #[test]
    fn bt_metrics_export_is_private_bounded_and_exact_v1_schema() {
        let dir = TestDir::new();
        let exporter = BtMetricsFileExporter::new(&dir.0).unwrap();
        assert_eq!(exporter.path(), dir.0.join("bt-metrics-v1.json"));
        let bytes = exporter.publish_once().unwrap();
        assert!(bytes > 0 && bytes <= MAX_BT_METRICS_BYTES);
        let raw = fs::read(exporter.path()).unwrap();
        assert_eq!(raw.len(), bytes);
        assert!(raw.len() <= MAX_BT_METRICS_BYTES);
        assert_eq!(fs::metadata(exporter.path()).unwrap().permissions().mode() & 0o777, 0o600);
        let doc: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(doc["schema_version"], 1);
        assert!(doc["sampled_at"].as_str().is_some_and(|s| s.ends_with('Z')));
        let backends = doc["backends"].as_array().unwrap();
        assert_eq!(backends.len(), 2);
        assert_eq!(backends[0]["backend"], "bluez");
        assert_eq!(backends[1]["backend"], "kernel");
        for backend in backends {
            let object = backend.as_object().unwrap();
            let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
            keys.sort_unstable();
            assert_eq!(
                keys,
                [
                    "backend",
                    "connect_attempts",
                    "connect_failures",
                    "connect_latency_ms",
                    "connect_successes",
                    "pairing_attempts",
                    "pairing_failures",
                    "pairing_latency_ms",
                    "pairing_successes",
                    "reconnect_attempts",
                    "reconnect_failures",
                    "reconnect_successes",
                    "time_to_carplay_ms",
                    "unexpected_drops",
                ]
            );
            for counter in [
                "connect_attempts",
                "connect_failures",
                "connect_successes",
                "pairing_attempts",
                "pairing_failures",
                "pairing_successes",
                "reconnect_attempts",
                "reconnect_failures",
                "reconnect_successes",
                "unexpected_drops",
            ] {
                assert!(backend[counter].is_u64(), "{counter} must be a numeric counter");
            }
            for latency in ["connect_latency_ms", "pairing_latency_ms", "time_to_carplay_ms"] {
                let summary = backend[latency].as_object().unwrap();
                let mut latency_keys: Vec<&str> = summary.keys().map(String::as_str).collect();
                latency_keys.sort_unstable();
                assert_eq!(latency_keys, ["average_ms", "count", "last_ms", "max_ms", "min_ms", "sum_ms"]);
                assert!(summary["count"].is_u64());
                assert!(summary["sum_ms"].is_u64());
                for optional in ["average_ms", "last_ms", "max_ms", "min_ms"] {
                    assert!(summary[optional].is_null() || summary[optional].is_number());
                }
            }
        }
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn unknown_protocol_export_is_private_bounded_and_exact_v1_schema() {
        let dir = TestDir::new();
        let exporter = UnknownProtocolFileExporter::new(&dir.0).unwrap();
        assert_eq!(exporter.path(), dir.0.join("unknown-protocol-v1.json"));
        let snapshot = UnknownProtocolSnapshot {
            schema_version: 1,
            entries: vec![UnknownProtocolEntry {
                channel: "iap2",
                kind: "message_id",
                key: "0x1234".into(),
                count: 3,
            }],
            dropped_distinct: 2,
            total_observations: 7,
        };
        let doc = UnknownProtocolV1::from_parts(snapshot, None, "2027-01-02T03:00:00.000Z".into());
        let bytes = exporter.publish_document(&doc).unwrap();
        assert!(bytes > 0 && bytes <= MAX_UNKNOWN_PROTOCOL_BYTES);
        let raw = fs::read(exporter.path()).unwrap();
        assert_eq!(raw.len(), bytes);
        assert_eq!(fs::metadata(exporter.path()).unwrap().permissions().mode() & 0o777, 0o600);
        let parsed: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(parsed["schema_version"], 1);
        assert_eq!(parsed["sampled_at"], "2027-01-02T03:00:00.000Z");
        assert_eq!(parsed["dropped_distinct"], 2);
        assert_eq!(parsed["total_observations"], 7);
        assert!(parsed.get("capture").is_none());
        let mut keys: Vec<&str> = parsed
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["dropped_distinct", "entries", "sampled_at", "schema_version", "total_observations",]
        );
        let entries = parsed["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["channel"], "iap2");
        assert_eq!(entries[0]["kind"], "message_id");
        assert_eq!(entries[0]["key"], "0x1234");
        assert_eq!(entries[0]["count"], 3);
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn unknown_protocol_capture_is_omitted_when_disabled_and_populated_when_enabled() {
        let snapshot = UnknownProtocolSnapshot {
            schema_version: 1,
            entries: Vec::new(),
            dropped_distinct: 0,
            total_observations: 0,
        };
        let disabled = UnknownProtocolV1::from_parts(snapshot.clone(), None, "t".into());
        let disabled_json: serde_json::Value = serde_json::from_slice(
            &disabled
                .to_bounded_json(MAX_UNKNOWN_PROTOCOL_BYTES)
                .unwrap(),
        )
        .unwrap();
        assert!(disabled_json.get("capture").is_none());

        let capture = UnknownProtocolCaptureSnapshot {
            schema_version: 1,
            enabled: true,
            entries: vec![unknown_protocol::UnknownProtocolCaptureEntry {
                channel: "iap2",
                kind: "message_id",
                key: "0x1234".into(),
                count: 1,
                redacted: false,
                byte_len: 2,
                hex: Some("abcd".into()),
                truncated: false,
            }],
            dropped_bytes: 0,
            dropped_entries: 0,
            truncated: false,
        };
        let enabled = UnknownProtocolV1::from_parts(snapshot, Some(capture), "t".into());
        let enabled_json: serde_json::Value =
            serde_json::from_slice(&enabled.to_bounded_json(MAX_UNKNOWN_PROTOCOL_BYTES).unwrap()).unwrap();
        let capture_json = enabled_json["capture"].as_object().unwrap();
        assert_eq!(capture_json["enabled"], true);
        assert_eq!(capture_json["entries"][0]["hex"], "abcd");
        assert_eq!(capture_json["entries"][0]["byte_len"], 2);
        assert_eq!(capture_json["truncated"], false);
    }

    #[test]
    fn unknown_protocol_large_capture_is_safely_truncated_within_size_limit() {
        let entries = (0..unknown_protocol::MAX_ENTRIES)
            .map(|i| UnknownProtocolEntry {
                channel: "airplay",
                kind: "command",
                key: format!("key-{i:0>44}"),
                count: u64::from(i as u32) + 1,
            })
            .collect();
        let snapshot = UnknownProtocolSnapshot {
            schema_version: 1,
            entries,
            dropped_distinct: 5,
            total_observations: 999,
        };
        let capture_entries = (0..unknown_protocol::MAX_CAPTURE_ENTRIES)
            .map(|i| unknown_protocol::UnknownProtocolCaptureEntry {
                channel: "iap2",
                kind: "message_id",
                key: format!("0x{i:x}"),
                count: 1,
                redacted: false,
                byte_len: unknown_protocol::MAX_CAPTURE_BYTES,
                hex: Some("ab".repeat(unknown_protocol::MAX_CAPTURE_BYTES)),
                truncated: false,
            })
            .collect();
        let capture = UnknownProtocolCaptureSnapshot {
            schema_version: 1,
            enabled: true,
            entries: capture_entries,
            dropped_bytes: 0,
            dropped_entries: 0,
            truncated: false,
        };
        let doc = UnknownProtocolV1::from_parts(snapshot, Some(capture), "t".into());
        let body = doc.to_bounded_json(MAX_UNKNOWN_PROTOCOL_BYTES).unwrap();
        assert!(body.len() <= MAX_UNKNOWN_PROTOCOL_BYTES);
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["schema_version"], 1);
        assert_eq!(parsed["entries"].as_array().unwrap().len(), unknown_protocol::MAX_ENTRIES);
        assert_eq!(parsed["dropped_distinct"], 5);
        assert_eq!(parsed["total_observations"], 999);
        let capture = parsed["capture"].as_object().unwrap();
        assert_eq!(capture["truncated"], true);
        let kept = capture["entries"].as_array().unwrap().len();
        assert!(kept < unknown_protocol::MAX_CAPTURE_ENTRIES);
        assert_eq!(
            capture["dropped_entries"].as_u64().unwrap(),
            (unknown_protocol::MAX_CAPTURE_ENTRIES - kept) as u64
        );
    }
}

#[cfg(test)]
mod now_playing_export_tests {
    use std::os::unix::fs::PermissionsExt;

    use catplay_carplay::now_playing::NowPlayingStore;
    use catplay_csm::msg::{NowPlayingUpdate, NowPlayingUpdateMediaItemAttributes};

    use super::*;

    #[test]
    fn file_exists_only_while_metadata_is_known() {
        let dir = std::env::temp_dir().join(format!("catplay-now-playing-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let hub = NowPlayingHub::default();
        let exporter = NowPlayingFileExporter {
            hub: hub.clone(),
            dir: dir.clone(),
        };
        let file = dir.join(NOW_PLAYING_FILENAME);

        exporter.publish_once().unwrap();
        assert!(!file.exists());

        let store = NowPlayingStore::new();
        hub.attach(store.reader());
        store.apply(&NowPlayingUpdate {
            media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
                media_item_title: Some("synthetic".into()),
                ..Default::default()
            }),
            ..Default::default()
        });
        exporter.publish_once().unwrap();
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(
            fs::read_to_string(&file)
                .unwrap()
                .contains("\"title\":\"synthetic\"")
        );

        store.clear();
        exporter.publish_once().unwrap();
        assert!(!file.exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod album_art_export_tests {
    use std::{
        ffi::OsString,
        os::unix::fs::{MetadataExt, PermissionsExt},
        sync::{Mutex, PoisonError},
        time::{SystemTime, UNIX_EPOCH},
    };

    use catplay_carplay::album_art::{AlbumArtError, AlbumArtStore, MIME_JPEG as ART_MIME_JPEG, MIME_PNG as ART_MIME_PNG};

    use super::*;
    use crate::status::RuntimeStatus;

    const JPEG_MAGIC: &[u8] = &[0xFF, 0xD8, 0xFF];
    const PNG_MAGIC: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    const SECRET_MARKER: &[u8] = b"SECRET_ALBUM_ART_PAYLOAD_4f1c";

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct TestDir(PathBuf);
    impl TestDir {
        fn new() -> Self {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "catplay-album-art-export-{}-{stamp}-{}",
                std::process::id(),
                next_temp_counter()
            ));
            fs::create_dir(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            Self(dir)
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct EnvGuard {
        saved: Vec<(&'static str, Option<OsString>)>,
    }
    impl EnvGuard {
        fn set(export: Option<&str>, now_playing: Option<&str>) -> Self {
            let values = [("CATPLAY_PRIVATE_SNAPSHOT_EXPORT", export), ("CATPLAY_NOW_PLAYING", now_playing)];
            let saved = values
                .iter()
                .map(|(name, _)| (*name, std::env::var_os(name)))
                .collect();
            for (name, value) in values {
                match value {
                    Some(value) => unsafe { std::env::set_var(name, value) },
                    None => unsafe { std::env::remove_var(name) },
                }
            }
            Self { saved }
        }
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (name, value) in &self.saved {
                match value {
                    Some(value) => unsafe { std::env::set_var(name, value) },
                    None => unsafe { std::env::remove_var(name) },
                }
            }
        }
    }

    fn with_env<T>(export: Option<&str>, now_playing: Option<&str>, f: impl FnOnce() -> T) -> T {
        let _lock = ENV_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let _guard = EnvGuard::set(export, now_playing);
        f()
    }

    fn jpeg() -> Vec<u8> {
        let mut bytes = JPEG_MAGIC.to_vec();
        bytes.extend_from_slice(SECRET_MARKER);
        bytes.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        bytes
    }

    fn png() -> Vec<u8> {
        let mut bytes = PNG_MAGIC.to_vec();
        bytes.extend_from_slice(SECRET_MARKER);
        bytes.extend_from_slice(&[0xCA, 0xFE, 0xBA, 0xBE]);
        bytes
    }

    fn store_with_art(bytes: &[u8], transfer_id: u8) -> (AlbumArtStore, AlbumArtHub, u64) {
        let store = AlbumArtStore::new();
        let hub = AlbumArtHub::default();
        hub.attach(store.reader());
        let generation = store.begin_track(Some(transfer_id));
        store
            .accept_artwork(transfer_id, generation, bytes)
            .unwrap();
        (store, hub, generation)
    }

    fn exporter(hub: AlbumArtHub, dir: &TestDir) -> AlbumArtFileExporter {
        AlbumArtFileExporter {
            hub,
            dir: dir.0.clone(),
            last_published: Mutex::new(None),
        }
    }

    fn assert_exported_pair(dir: &TestDir, bytes: &[u8], transfer_id: u8, generation: u64, expected_mime: &str) {
        let metadata_path = dir.0.join(ALBUM_ART_METADATA_FILENAME);
        let binary_path = dir.0.join(ALBUM_ART_BIN_FILENAME);
        let metadata = fs::read(&metadata_path).unwrap();
        assert!(metadata.len() <= MAX_ALBUM_ART_METADATA_BYTES);
        assert!(metadata.len() <= 1024);
        let doc: serde_json::Value = serde_json::from_slice(&metadata).unwrap();
        assert_eq!(doc["schema_version"].as_u64(), Some(1));
        assert_eq!(doc["mime"], expected_mime);
        assert_eq!(doc["byte_len"].as_u64(), Some(bytes.len() as u64));
        assert_eq!(doc["transfer_id"].as_u64(), Some(u64::from(transfer_id)));
        assert_eq!(doc["generation"].as_u64(), Some(generation));
        assert_eq!(doc["bin_file"], ALBUM_ART_BIN_FILENAME);
        assert!(
            doc["sampled_at"]
                .as_str()
                .is_some_and(|value| value.ends_with('Z') && value.contains('T'))
        );
        assert_eq!(doc.as_object().unwrap().len(), 7);
        assert!(!String::from_utf8_lossy(&metadata).contains("SECRET_ALBUM_ART_PAYLOAD"));
        assert_eq!(fs::read(&binary_path).unwrap(), bytes);
        assert!(fs::read(&binary_path).unwrap().len() <= MAX_ALBUM_ART_BYTES);
        for path in [&metadata_path, &binary_path] {
            assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 2);
    }

    #[test]
    fn jpeg_artwork_exports_exact_private_pair_and_matching_metadata() {
        with_env(Some("1"), Some("1"), || {
            let dir = TestDir::new();
            let bytes = jpeg();
            let (_store, hub, generation) = store_with_art(&bytes, 129);
            exporter(hub, &dir).publish_once().unwrap();
            assert_exported_pair(&dir, &bytes, 129, generation, "image/jpeg");
        });
    }

    #[test]
    fn png_artwork_exports_exact_private_pair_and_matching_metadata() {
        with_env(Some("1"), Some("1"), || {
            let dir = TestDir::new();
            let bytes = png();
            let (_store, hub, generation) = store_with_art(&bytes, 7);
            exporter(hub, &dir).publish_once().unwrap();
            assert_exported_pair(&dir, &bytes, 7, generation, "image/png");
        });
    }

    #[test]
    fn replacement_publishes_clean_b_pair_and_unchanged_art_refreshes_metadata_only() {
        with_env(Some("1"), Some("1"), || {
            let dir = TestDir::new();
            let store = AlbumArtStore::new();
            let hub = AlbumArtHub::default();
            hub.attach(store.reader());
            let exporter = exporter(hub, &dir);
            let metadata_path = dir.0.join(ALBUM_ART_METADATA_FILENAME);
            let binary_path = dir.0.join(ALBUM_ART_BIN_FILENAME);

            let art_a = jpeg();
            let generation_a = store.begin_track(Some(1));
            store.accept_artwork(1, generation_a, &art_a).unwrap();
            exporter.publish_once().unwrap();
            assert_exported_pair(&dir, &art_a, 1, generation_a, "image/jpeg");

            let metadata_inode = fs::metadata(&metadata_path).unwrap().ino();
            let binary_inode = fs::metadata(&binary_path).unwrap().ino();
            let metadata_before: serde_json::Value = serde_json::from_slice(&fs::read(&metadata_path).unwrap()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(2));
            exporter.publish_once().unwrap();
            assert_eq!(fs::metadata(&binary_path).unwrap().ino(), binary_inode);
            assert_ne!(fs::metadata(&metadata_path).unwrap().ino(), metadata_inode);
            assert_exported_pair(&dir, &art_a, 1, generation_a, "image/jpeg");
            let metadata_after: serde_json::Value = serde_json::from_slice(&fs::read(&metadata_path).unwrap()).unwrap();
            assert_ne!(metadata_after["sampled_at"], metadata_before["sampled_at"]);

            let art_b = png();
            let generation_b = store.begin_track(Some(2));
            store.accept_artwork(2, generation_b, &art_b).unwrap();
            exporter.publish_once().unwrap();
            assert!(generation_b > generation_a);
            assert_exported_pair(&dir, &art_b, 2, generation_b, "image/png");
            let metadata: serde_json::Value = serde_json::from_slice(&fs::read(&metadata_path).unwrap()).unwrap();
            assert_eq!(metadata["transfer_id"].as_u64(), Some(2));
            assert_eq!(metadata["generation"].as_u64(), Some(generation_b));
        });
    }

    #[test]
    fn same_generation_and_length_with_different_bytes_republishes_binary() {
        with_env(Some("1"), Some("1"), || {
            let dir = TestDir::new();
            let hub = AlbumArtHub::default();
            let exporter = exporter(hub.clone(), &dir);
            let binary_path = dir.0.join(ALBUM_ART_BIN_FILENAME);

            let art_a = jpeg();
            let store_a = AlbumArtStore::new();
            hub.attach(store_a.reader());
            let generation_a = store_a.begin_track(Some(5));
            store_a.accept_artwork(5, generation_a, &art_a).unwrap();
            exporter.publish_once().unwrap();
            let binary_inode = fs::metadata(&binary_path).unwrap().ino();

            let mut art_b = art_a.clone();
            *art_b.last_mut().unwrap() ^= 0xFF;
            let store_b = AlbumArtStore::new();
            hub.attach(store_b.reader());
            let generation_b = store_b.begin_track(Some(5));
            assert_eq!(generation_b, generation_a);
            store_b.accept_artwork(5, generation_b, &art_b).unwrap();
            assert_eq!(art_b.len(), art_a.len());
            exporter.publish_once().unwrap();
            assert_ne!(fs::metadata(&binary_path).unwrap().ino(), binary_inode);
            assert_exported_pair(&dir, &art_b, 5, generation_b, "image/jpeg");
        });
    }

    #[test]
    fn clear_track_change_without_art_and_session_end_remove_both_files() {
        with_env(Some("1"), Some("1"), || {
            let dir = TestDir::new();
            let store = AlbumArtStore::new();
            let hub = AlbumArtHub::default();
            hub.attach(store.reader());
            let exporter = exporter(hub, &dir);
            let metadata_path = dir.0.join(ALBUM_ART_METADATA_FILENAME);
            let binary_path = dir.0.join(ALBUM_ART_BIN_FILENAME);

            let generation = store.begin_track(Some(1));
            store.accept_artwork(1, generation, &jpeg()).unwrap();
            exporter.publish_once().unwrap();
            assert!(metadata_path.exists() && binary_path.exists());

            store.clear();
            exporter.publish_once().unwrap();
            assert!(!metadata_path.exists() && !binary_path.exists());
            assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);

            let generation = store.begin_track(Some(2));
            store.accept_artwork(2, generation, &png()).unwrap();
            exporter.publish_once().unwrap();
            assert!(metadata_path.exists() && binary_path.exists());

            store.begin_track(None);
            exporter.publish_once().unwrap();
            assert!(!metadata_path.exists() && !binary_path.exists());
            assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);

            let generation = store.begin_track(Some(3));
            store.accept_artwork(3, generation, &jpeg()).unwrap();
            exporter.publish_once().unwrap();
            assert!(metadata_path.exists() && binary_path.exists());

            drop(store);
            exporter.publish_once().unwrap();
            assert!(!metadata_path.exists() && !binary_path.exists());
            assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);
        });
    }

    #[test]
    fn oversized_and_invalid_artwork_are_rejected() {
        let jpeg = jpeg();
        let png = png();
        assert!(validate_album_art_parts(ART_MIME_JPEG, &jpeg).is_ok());
        assert!(validate_album_art_parts(ART_MIME_PNG, &png).is_ok());

        let mut max_sized = vec![0u8; MAX_ALBUM_ART_BYTES];
        max_sized[..JPEG_MAGIC.len()].copy_from_slice(JPEG_MAGIC);
        assert!(validate_album_art_parts(ART_MIME_JPEG, &max_sized).is_ok());

        let mut oversized = vec![0u8; MAX_ALBUM_ART_BYTES + 1];
        oversized[..JPEG_MAGIC.len()].copy_from_slice(JPEG_MAGIC);
        assert!(matches!(
            validate_album_art_parts(ART_MIME_JPEG, &oversized),
            Err(StatusExportError::TooLarge)
        ));
        assert!(matches!(
            validate_album_art_parts(ART_MIME_JPEG, &[]),
            Err(StatusExportError::InvalidArtwork)
        ));
        assert!(matches!(
            validate_album_art_parts(ART_MIME_JPEG, b"not an image"),
            Err(StatusExportError::InvalidArtwork)
        ));
        assert!(matches!(
            validate_album_art_parts(ART_MIME_PNG, &jpeg),
            Err(StatusExportError::InvalidArtwork)
        ));
        assert!(matches!(
            validate_album_art_parts("image/gif", &jpeg),
            Err(StatusExportError::InvalidArtwork)
        ));
    }

    #[test]
    fn store_rejects_oversized_and_invalid_artwork_without_exporting() {
        with_env(Some("1"), Some("1"), || {
            let dir = TestDir::new();
            let store = AlbumArtStore::new();
            let hub = AlbumArtHub::default();
            hub.attach(store.reader());
            let exporter = exporter(hub, &dir);
            let metadata_path = dir.0.join(ALBUM_ART_METADATA_FILENAME);
            let binary_path = dir.0.join(ALBUM_ART_BIN_FILENAME);
            fs::write(&metadata_path, b"stale metadata").unwrap();
            fs::write(&binary_path, b"stale bytes").unwrap();

            let generation = store.begin_track(Some(9));
            let mut oversized = vec![0u8; MAX_ARTWORK_BYTES + 1];
            oversized[..JPEG_MAGIC.len()].copy_from_slice(JPEG_MAGIC);
            assert_eq!(store.accept_artwork(9, generation, &oversized), Err(AlbumArtError::TooLarge));
            assert_eq!(
                store.accept_artwork(9, generation, b"not an image"),
                Err(AlbumArtError::InvalidImageMagic)
            );
            assert_eq!(store.accept_artwork(9, generation, b""), Err(AlbumArtError::InvalidImageMagic));
            exporter.publish_once().unwrap();
            assert!(!metadata_path.exists() && !binary_path.exists());
            assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);
        });
    }

    #[test]
    fn export_has_zero_effect_when_either_opt_in_is_off() {
        let cases: [(Option<&str>, Option<&str>); 6] = [
            (None, Some("1")),
            (Some("1"), None),
            (None, None),
            (Some("0"), Some("1")),
            (Some("1"), Some("0")),
            (Some("true"), Some("1")),
        ];
        for (export, now_playing) in cases {
            with_env(export, now_playing, || {
                let dir = TestDir::new();
                let (_store, hub, _) = store_with_art(&jpeg(), 4);
                exporter(hub, &dir).publish_once().unwrap();
                assert!(!dir.0.join(ALBUM_ART_METADATA_FILENAME).exists());
                assert!(!dir.0.join(ALBUM_ART_BIN_FILENAME).exists());
                assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);
            });
        }
    }

    #[test]
    fn publish_error_removes_stale_binary_and_never_leaves_partial_pair() {
        with_env(Some("1"), Some("1"), || {
            let dir = TestDir::new();
            let bytes = jpeg();
            let (_store, hub, _) = store_with_art(&bytes, 5);
            let metadata_path = dir.0.join(ALBUM_ART_METADATA_FILENAME);
            let binary_path = dir.0.join(ALBUM_ART_BIN_FILENAME);
            fs::write(&metadata_path, b"old metadata").unwrap();
            fs::write(&binary_path, b"old bytes").unwrap();
            fs::remove_file(&metadata_path).unwrap();
            fs::create_dir(&metadata_path).unwrap();

            let result = exporter(hub, &dir).publish_once();
            assert!(result.is_err());
            assert!(!binary_path.exists(), "publish error must remove stale binary");
            assert!(metadata_path.is_dir(), "obstructed metadata destination is not a stale file");
            assert!(
                !fs::symlink_metadata(&metadata_path)
                    .unwrap()
                    .file_type()
                    .is_file()
            );
            assert!(fs::read_dir(&dir.0).unwrap().all(|entry| {
                !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains(".tmp-")
            }));
        });
    }

    #[test]
    fn publisher_takeover_and_drop_remove_stale_album_art_files() {
        let dir = TestDir::new();
        let source = RuntimeStatus::new();
        let now = Instant::now();
        for name in [ALBUM_ART_METADATA_FILENAME, ALBUM_ART_BIN_FILENAME] {
            fs::write(dir.0.join(name), b"stale previous process").unwrap();
        }
        let worker = RuntimeSnapshotPublisher::new(source.reader(), &dir.0, now).unwrap();
        for name in [ALBUM_ART_METADATA_FILENAME, ALBUM_ART_BIN_FILENAME] {
            assert!(!dir.0.join(name).exists(), "takeover must remove stale album art");
            fs::write(dir.0.join(name), b"stale current process").unwrap();
        }
        drop(worker);
        for name in [ALBUM_ART_METADATA_FILENAME, ALBUM_ART_BIN_FILENAME] {
            assert!(!dir.0.join(name).exists(), "drop must remove album art");
        }
    }
}
