//! Private, controller-address-scoped BR/EDR link key storage.
use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use macaddr::MacAddr6;

const MAGIC: &[u8] = b"CPBT\x01";
const KEY_SIZE: usize = 25;
pub const MAX_KEYS: usize = 64;
const MAX_SIZE: usize = MAGIC.len() + MAX_KEYS * KEY_SIZE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BondMode {
    NumericComparison,
    JustWorks,
}

impl BondMode {
    fn allowed_key_types(self) -> &'static [u8] {
        match self {
            Self::NumericComparison => &[0x05, 0x08],
            Self::JustWorks => &[0x04, 0x07],
        }
    }

    fn filename(self, stem: &str) -> String {
        match self {
            Self::NumericComparison => format!("{stem}.keys"),
            Self::JustWorks => format!("{stem}.just-works.keys"),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Key([u8; KEY_SIZE]);

pub type Keys = BTreeMap<[u8; 6], Key>;

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid CatPlay Bluetooth bond store")
}

impl Key {
    pub fn parse(bytes: &[u8], mode: BondMode) -> io::Result<Self> {
        let bytes: [u8; KEY_SIZE] = bytes.try_into().map_err(|_| invalid())?;
        if bytes[..6] == [0; 6]
            || bytes[6] != 0
            || !mode.allowed_key_types().contains(&bytes[7])
            || bytes[24] != 0
        {
            return Err(invalid());
        }
        Ok(Self(bytes))
    }

    pub fn address(&self) -> [u8; 6] {
        self.0[..6].try_into().unwrap()
    }

    pub fn key_type(&self) -> u8 {
        self.0[7]
    }
}

fn decode(data: &[u8], mode: BondMode) -> io::Result<Keys> {
    let records = data.strip_prefix(MAGIC).ok_or_else(invalid)?;
    if data.len() > MAX_SIZE || records.len() % KEY_SIZE != 0 {
        return Err(invalid());
    }
    let mut keys = Keys::new();
    for record in records.chunks_exact(KEY_SIZE) {
        let key = Key::parse(record, mode)?;
        if keys.insert(key.address(), key).is_some() {
            return Err(invalid());
        }
    }
    Ok(keys)
}

pub fn load_payload(keys: &Keys) -> Vec<u8> {
    // Debug keys disabled, followed by little-endian count and wire records.
    let mut payload = vec![0];
    payload.extend_from_slice(&(keys.len() as u16).to_le_bytes());
    for key in keys.values() {
        payload.extend_from_slice(&key.0);
    }
    payload
}

pub struct Store {
    dir: File,
    stem: String,
}

impl Store {
    pub fn open(path: &Path, adapter: MacAddr6) -> io::Result<Self> {
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Bluetooth bond directory must be absolute",
            ));
        }
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)?;
        let meta = dir.metadata()?;
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o7777 != 0o700 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Bluetooth bond directory must be owned by the service with mode 0700",
            ));
        }
        // The service configuration fixes the state directory. Hold the
        // exclusive lock until the controller task and listeners have exited.
        if unsafe { libc::flock(dir.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let stem = adapter.to_string().replace(':', "");
        Ok(Self { dir, stem })
    }

    fn filename(&self, mode: BondMode) -> CString {
        CString::new(mode.filename(&self.stem)).unwrap()
    }

    fn temporary(&self, mode: BondMode) -> CString {
        CString::new(format!("{}.tmp", mode.filename(&self.stem))).unwrap()
    }

    fn open_relative(&self, name: &CStr, flags: libc::c_int) -> io::Result<File> {
        let descriptor = unsafe {
            libc::openat(
                self.dir.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
                0o600 as libc::mode_t,
            )
        };
        if descriptor < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_fd(descriptor) })
    }

    pub fn read(&self, mode: BondMode) -> io::Result<Keys> {
        let filename = self.filename(mode);
        let file = match self.open_relative(&filename, libc::O_RDONLY) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Keys::new()),
            Err(error) => return Err(error),
        };
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o7777 != 0o600 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unsafe Bluetooth bond file ownership or mode",
            ));
        }
        let mut data = Vec::new();
        file.take((MAX_SIZE + 1) as u64).read_to_end(&mut data)?;
        decode(&data, mode)
    }

    fn remove_temporary(&self, temporary: &CStr) -> io::Result<()> {
        if unsafe { libc::unlinkat(self.dir.as_raw_fd(), temporary.as_ptr(), 0) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::NotFound {
                return Err(error);
            }
        }
        Ok(())
    }

    pub fn write(&self, mode: BondMode, keys: &Keys) -> io::Result<()> {
        if keys.len() > MAX_KEYS {
            return Err(invalid());
        }
        let filename = self.filename(mode);
        let temporary = self.temporary(mode);
        self.remove_temporary(&temporary)?;
        let result = (|| {
            let mut file = self.open_relative(&temporary, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)?;
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            file.write_all(MAGIC)?;
            for key in keys.values() {
                file.write_all(&key.0)?;
            }
            file.sync_all()?;
            let dir = self.dir.as_raw_fd();
            if unsafe { libc::renameat(dir, temporary.as_ptr(), dir, filename.as_ptr()) } < 0 {
                return Err(io::Error::last_os_error());
            }
            self.dir.sync_all()
        })();
        if result.is_err() {
            let _ = self.remove_temporary(&temporary);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    fn fixture(mode: BondMode, key_type: u8) -> Key {
        let mut bytes = [0; KEY_SIZE];
        bytes[0] = 1;
        bytes[7] = key_type;
        Key::parse(&bytes, mode).unwrap()
    }

    #[test]
    fn malformed_duplicate_and_cross_mode_records_are_rejected() {
        for (mode, ok, bad) in [
            (BondMode::NumericComparison, 8, 7),
            (BondMode::NumericComparison, 5, 4),
            (BondMode::JustWorks, 7, 8),
            (BondMode::JustWorks, 4, 5),
        ] {
            let mut bytes = MAGIC.to_vec();
            let mut bad_key = fixture(mode, ok).0;
            bad_key[7] = bad;
            bytes.extend_from_slice(&bad_key);
            assert!(decode(&bytes, mode).is_err());
            let mut bytes = MAGIC.to_vec();
            bytes.extend_from_slice(&fixture(mode, ok).0);
            assert!(decode(&bytes, mode).is_ok());
            bytes.extend_from_slice(&fixture(mode, ok).0);
            assert!(decode(&bytes, mode).is_err());
            assert!(decode(&[0; MAX_SIZE + 1], mode).is_err());
        }
    }

    #[test]
    fn atomic_private_roundtrip_and_exclusive_lock() {
        let dir = std::env::temp_dir().join(format!("catplay-bonds-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let adapter = MacAddr6::new(1, 1, 2, 3, 5, 8);
        let store = Store::open(&dir, adapter).unwrap();
        assert!(Store::open(&dir, adapter).is_err());
        assert!(store.read(BondMode::NumericComparison).unwrap().is_empty());
        let key = fixture(BondMode::NumericComparison, 8);
        let keys = BTreeMap::from([(key.address(), key)]);
        store.write(BondMode::NumericComparison, &keys).unwrap();
        assert_eq!(
            load_payload(&store.read(BondMode::NumericComparison).unwrap()),
            load_payload(&keys)
        );
        let file = dir.join("010102030508.keys");
        assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o600);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(store.read(BondMode::NumericComparison).is_err());
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink("/dev/null", &file).unwrap();
        assert!(store.read(BondMode::NumericComparison).is_err());
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn just_works_store_is_distinct_and_mode_scoped() {
        let dir = std::env::temp_dir().join(format!("catplay-bonds-jw-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let adapter = MacAddr6::new(1, 1, 2, 3, 5, 8);
        let store = Store::open(&dir, adapter).unwrap();
        let key = fixture(BondMode::JustWorks, 7);
        let keys = BTreeMap::from([(key.address(), key)]);
        store.write(BondMode::JustWorks, &keys).unwrap();
        assert!(store.read(BondMode::NumericComparison).unwrap().is_empty());
        assert_eq!(store.read(BondMode::JustWorks).unwrap().len(), 1);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
