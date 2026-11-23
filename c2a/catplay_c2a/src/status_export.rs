//! Optional, read-only status-v1 cross-process file handoff.
//!
//! NO background task, listener, filesystem modification or runtime startup is
//! performed by linking this module. A future reviewed integration owner must
//! explicitly create the private tmpfs directory and call `publish_once`.
//! Browser clients should only read through a separate validated HTTP endpoint.
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use crate::status::{Freshness, StatusEncodeError, StatusReader};

pub const STATUS_FILENAME: &str = "status-v1.json";
pub const MAX_STATUS_BYTES: usize = 16 * 1024;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, thiserror::Error)]
pub enum StatusExportError {
    #[error("unsafe or missing private status directory")]
    UnsafeDirectory,
    #[error("status source is stale")]
    Stale,
    #[error("status exceeds the 16-KiB wire limit")]
    TooLarge,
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
    if !meta.file_type().is_dir() || meta.mode() & 0o077 != 0 || meta.uid() != unsafe { libc::geteuid() } {
        return Err(StatusExportError::UnsafeDirectory);
    }
    Ok(())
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
        if body.len() > MAX_STATUS_BYTES {
            return Err(StatusExportError::TooLarge);
        }

        let count = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temporary = self
            .dir
            .join(format!(".{STATUS_FILENAME}.tmp-{}-{count}", std::process::id()));
        // `create_new` fails on preexisting symlinks/files; 0600 is the most
        // permissive mode even under a liberal umask. No secret logging.
        let result = (|| -> std::io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)?;
            file.write_all(&body)?;
            file.flush()?;
            drop(file);
            fs::rename(&temporary, self.path())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result?;
        Ok(body.len())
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
                TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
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
}
