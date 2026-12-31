//! Bounded, symlink-refusing access to the small text files kept in `/persist`.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicUsize, Ordering},
    },
};
#[cfg(unix)]
use std::{thread, time::Duration};

pub(crate) const MAX_BYTES: u64 = 8 * 1024;
/// Bound on waiting for another process's lock: 20 x 10 ms.
#[cfg(unix)]
const LOCK_ATTEMPTS: u32 = 20;
#[cfg(unix)]
const LOCK_RETRY_DELAY: Duration = Duration::from_millis(10);

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn check_path(path: &Path) -> io::Result<()> {
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return Err(invalid("path must be absolute and free of '..'"));
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() => Err(invalid("not a regular file")),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// `Ok(None)` when the file does not exist. Oversized, non-UTF-8 and
/// non-regular files are errors so that callers never overwrite them.
pub(crate) fn read(path: &Path) -> io::Result<Option<String>> {
    check_path(path)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = match options.open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if !file.metadata()?.is_file() {
        return Err(invalid("not a regular file"));
    }
    let mut text = String::new();
    file.take(MAX_BYTES + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_BYTES {
        return Err(invalid("file is too large"));
    }
    Ok(Some(text))
}

/// Replace the file through a fsynced temporary file and rename.
pub(crate) fn write_atomic(path: &Path, content: &str) -> io::Result<()> {
    static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
    check_path(path)?;
    if content.len() as u64 > MAX_BYTES {
        return Err(invalid("content is too large"));
    }
    let temp = sibling(path, &format!(".tmp.{}.{}", std::process::id(), SEQUENCE.fetch_add(1, Ordering::Relaxed)))?;
    let result = (|| {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&temp)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        #[cfg(unix)]
        if let Some(parent) = path.parent() {
            File::open(parent)?.sync_all()?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn sibling(path: &Path, suffix: &str) -> io::Result<PathBuf> {
    let mut name = path.file_name().ok_or_else(|| invalid("path has no file name"))?.to_os_string();
    name.push(suffix);
    Ok(path.with_file_name(name))
}

/// Serializes read-modify-write cycles between threads and, on Unix, between
/// processes (for example the receiver and a settings UI). Fails with
/// `WouldBlock` instead of stalling when another process keeps the file locked.
pub(crate) struct Lock {
    _thread: MutexGuard<'static, ()>,
    #[cfg(unix)]
    _process: File,
}

pub(crate) fn lock(path: &Path) -> io::Result<Lock> {
    static THREADS: Mutex<()> = Mutex::new(());
    check_path(path)?;
    let thread = THREADS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    #[cfg(unix)]
    let process = {
        use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(sibling(path, ".lock")?)?;
        let mut attempt = 1;
        // SAFETY: the descriptor stays open for the lifetime of `Lock`.
        while unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let err = io::Error::last_os_error();
            if !matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) {
                return Err(err);
            }
            if attempt == LOCK_ATTEMPTS {
                return Err(io::Error::new(io::ErrorKind::WouldBlock, "timed out waiting for the file lock"));
            }
            attempt += 1;
            thread::sleep(LOCK_RETRY_DELAY);
        }
        file
    };
    Ok(Lock {
        _thread: thread,
        #[cfg(unix)]
        _process: process,
    })
}

#[cfg(test)]
pub(crate) fn test_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("catplay-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn contended_lock_times_out_and_recovers() {
        let dir = test_dir("lock");
        let path = dir.join("value");
        // A separate open file description contends like another process.
        let holder = File::create(dir.join("value.lock")).unwrap();
        // SAFETY: `holder` owns the descriptor.
        assert_eq!(unsafe { libc::flock(holder.as_raw_fd(), libc::LOCK_EX) }, 0);
        assert_eq!(lock(&path).err().map(|err| err.kind()), Some(io::ErrorKind::WouldBlock));
        drop(holder);
        assert!(lock(&path).is_ok());
        fs::remove_dir_all(dir).unwrap();
    }
}
