use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

/// Opt-in persistent wireless receiver identity/state.
///
/// Files are created with private permissions and never logged. The directory
/// must be private (0700) and owned by the running service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WirelessIdentityPaths {
    dir: PathBuf,
}

impl WirelessIdentityPaths {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn homekit_db(&self) -> PathBuf {
        self.dir.join("homekit_rx_db.bin")
    }

    pub fn wifi_secret(&self) -> PathBuf {
        self.dir.join("wifi_wpa2_psk")
    }

    pub fn bt_last_connect(&self) -> PathBuf {
        self.dir.join("bt_last_connect")
    }

    pub fn ensure_private_dir(&self) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        set_private_dir(&self.dir)
    }

    /// Loads a persisted WPA2 passphrase, or generates and stores a new one.
    /// The generated passphrase uses 32 hex chars (16 random bytes), which fits
    /// WPA2-PSK ASCII constraints and avoids ambiguous symbols.
    pub fn load_or_create_wifi_passphrase(&self) -> io::Result<String> {
        self.ensure_private_dir()?;
        match fs::read_to_string(self.wifi_secret()) {
            Ok(existing) => {
                let pass = existing.trim_end_matches(['\n', '\r']).to_string();
                validate_wpa_passphrase(&pass)?;
                Ok(pass)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let pass = random_hex_passphrase()?;
                write_private_file(&self.wifi_secret(), pass.as_bytes())?;
                Ok(pass)
            }
            Err(err) => Err(err),
        }
    }

    /// Loads a persisted WPA2 passphrase if present.
    pub fn load_wifi_passphrase(&self) -> io::Result<Option<String>> {
        match fs::read_to_string(self.wifi_secret()) {
            Ok(existing) => {
                let pass = existing.trim_end_matches(['\n', '\r']).to_string();
                validate_wpa_passphrase(&pass)?;
                Ok(Some(pass))
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Persists a WPA2 passphrase. Existing content is replaced atomically.
    pub fn save_wifi_passphrase(&self, passphrase: &str) -> io::Result<()> {
        validate_wpa_passphrase(passphrase)?;
        self.ensure_private_dir()?;
        write_private_file(&self.wifi_secret(), passphrase.as_bytes())
    }

    /// Removes persisted state files but keeps the directory. This is explicit
    /// revocation/reset; it does not touch BlueZ adapter state.
    pub fn reset(&self) -> io::Result<()> {
        for path in [self.homekit_db(), self.wifi_secret(), self.bt_last_connect()] {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }
}

pub fn validate_wpa_passphrase(passphrase: &str) -> io::Result<()> {
    if !(8..=63).contains(&passphrase.len()) || !passphrase.is_ascii() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "WPA passphrase must be 8-63 ASCII bytes",
        ));
    }
    if passphrase.chars().any(|c| c.is_ascii_control()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "WPA passphrase must not contain control characters",
        ));
    }
    Ok(())
}

fn random_hex_passphrase() -> io::Result<String> {
    use std::fs::File;
    use std::io::Read;
    let mut bytes = [0u8; 16];
    let mut f = File::open("/dev/urandom")?;
    f.read_exact(&mut bytes)?;
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

fn write_private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| io::Error::other("missing parent"))?;
    let tmp = parent.join(format!(".{}.tmp", path.file_name().and_then(|n| n.to_str()).unwrap_or("state")));
    {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    sync_dir(parent)?;
    Ok(())
}

fn set_private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = fs::metadata(path)?;
        if !meta.is_dir() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "state path is not a directory"));
        }
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
        // Best-effort ownership check: refuse group/world readable dirs.
        let meta = fs::metadata(path)?;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "state directory must be private (0700)",
            ));
        }
    }
    Ok(())
}

fn sync_dir(_path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let f = fs::File::open(_path)?;
        f.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir() -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "catplay-wireless-identity-{}-{}-{n}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        dir
    }

    #[test]
    fn generates_and_persists_private_wifi_passphrase() {
        let dir = temp_dir();
        let paths = WirelessIdentityPaths::new(&dir);
        let a = paths.load_or_create_wifi_passphrase().unwrap();
        let b = paths.load_or_create_wifi_passphrase().unwrap();
        assert_eq!(a, b);
        validate_wpa_passphrase(&a).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(paths.wifi_secret()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_invalid_or_missing_secrets_safely() {
        let dir = temp_dir();
        let paths = WirelessIdentityPaths::new(&dir);
        assert!(paths.load_wifi_passphrase().unwrap().is_none());
        assert!(paths.save_wifi_passphrase("short").is_err());
        assert!(paths.save_wifi_passphrase("bad\npass").is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reset_removes_persisted_state() {
        let dir = temp_dir();
        let paths = WirelessIdentityPaths::new(&dir);
        paths.save_wifi_passphrase("abcdefghijklmnop").unwrap();
        fs::write(paths.homekit_db(), b"db").unwrap();
        fs::write(paths.bt_last_connect(), b"00:11:22:33:44:55\n").unwrap();
        paths.reset().unwrap();
        assert!(!paths.wifi_secret().exists());
        assert!(!paths.homekit_db().exists());
        assert!(!paths.bt_last_connect().exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
