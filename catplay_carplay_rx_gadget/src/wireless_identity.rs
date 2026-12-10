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

    pub fn wifi_direct_ssid_file(&self) -> PathBuf {
        self.dir.join("wifi_direct_ssid")
    }

    pub fn bt_last_connect(&self) -> PathBuf {
        self.dir.join("bt_last_connect")
    }

    fn selected_peer(&self) -> PathBuf {
        self.dir.join("selected_classic_peer")
    }

    /// Only an explicitly selected peer belongs here; never use the last
    /// inbound connection or the automatic Bluetooth connection cache.
    pub fn load_selected_peer(&self) -> io::Result<Option<u64>> {
        self.ensure_private_dir()?;
        match read_private_file(&self.selected_peer()) {
            Ok(bytes) => {
                let bytes: [u8; 8] = bytes.try_into().map_err(|_| io::Error::new(
                    io::ErrorKind::InvalidData, "invalid saved peer identity"))?;
                let raw = u64::from_be_bytes(bytes);
                validate_classic_peer(raw)?;
                Ok(Some(raw))
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub fn save_selected_peer(&self, raw: u64) -> io::Result<()> {
        validate_classic_peer(raw)?;
        self.ensure_private_dir()?;
        write_private_file(&self.selected_peer(), &raw.to_be_bytes())
    }

    pub fn forget_selected_peer(&self) -> io::Result<()> {
        self.ensure_private_dir()?;
        match fs::symlink_metadata(self.selected_peer()) {
            Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
                fs::remove_file(self.selected_peer())?;
                sync_dir(&self.dir)
            }
            Ok(_) => Err(io::Error::new(io::ErrorKind::InvalidInput, "saved peer must be a regular file")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    pub fn ensure_private_dir(&self) -> io::Result<()> {
        ensure_private_dir_path(&self.dir)
    }

    /// Loads a persisted WPA2 passphrase, or generates and stores a new one.
    /// The generated passphrase uses 32 hex chars (16 random bytes), which fits
    /// WPA2-PSK ASCII constraints and avoids ambiguous symbols.
    pub fn load_or_create_wifi_passphrase(&self) -> io::Result<String> {
        self.ensure_private_dir()?;
        match read_private_file(&self.wifi_secret()) {
            Ok(existing) => {
                let pass = String::from_utf8(existing)
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "WPA passphrase must be UTF-8"))?;
                let pass = pass.trim_end_matches(['\n', '\r']).to_string();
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
        self.ensure_private_dir()?;
        match read_private_file(&self.wifi_secret()) {
            Ok(existing) => {
                let pass = String::from_utf8(existing)
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "WPA passphrase must be UTF-8"))?;
                let pass = pass.trim_end_matches(['\n', '\r']).to_string();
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

    /// Loads the persisted Managed Wi-Fi Direct hotspot SSID if present.
    /// Never creates one.
    pub fn load_wifi_direct_ssid(&self) -> io::Result<Option<String>> {
        self.ensure_private_dir()?;
        match read_private_file(&self.wifi_direct_ssid_file()) {
            Ok(existing) => {
                let ssid = String::from_utf8(existing)
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "hotspot SSID must be UTF-8"))?;
                let ssid = ssid.trim_end_matches(['\n', '\r']).to_string();
                validate_wifi_direct_ssid(&ssid)?;
                Ok(Some(ssid))
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Called only when the operator explicitly selects the Managed Wi-Fi
    /// Direct hotspot mode. A non-blank SSID is a manual choice and is
    /// returned as `None` with no state write. For a blank SSID, the
    /// persisted generated name is reused, or a new one is generated and
    /// stored. Startup, readiness and launch must not call this.
    pub fn ssid_for_hotspot_selection(&self, current: &str) -> io::Result<Option<String>> {
        if !current.trim().is_empty() {
            return Ok(None);
        }
        if let Some(existing) = self.load_wifi_direct_ssid()? {
            return Ok(Some(existing));
        }
        let ssid = wifi_direct_ssid_from_random(random_bytes::<4>()?);
        validate_wifi_direct_ssid(&ssid)?;
        write_private_file(&self.wifi_direct_ssid_file(), ssid.as_bytes())?;
        Ok(Some(ssid))
    }    /// Removes persisted state files but keeps the directory. This is explicit
    /// revocation/reset; it does not touch BlueZ adapter state.
    pub fn reset(&self) -> io::Result<()> {
        self.ensure_private_dir()?;
        for path in [
            self.homekit_db(),
            self.wifi_secret(),
            self.wifi_direct_ssid_file(),
            self.bt_last_connect(),
            self.selected_peer(),
        ] {
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    fs::remove_file(&path)?;
                }
                Ok(meta) if meta.is_file() => {
                    fs::remove_file(&path)?;
                }
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "state file must be a regular file",
                    ));
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }
}

fn validate_classic_peer(raw: u64) -> io::Result<()> {
    if raw == 0 || raw >> 48 != 0 || raw.to_be_bytes()[2] & 1 != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid Classic peer address"));
    }
    Ok(())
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
    Ok(hex_lower(&random_bytes::<16>()?))
}

/// Managed Wi-Fi Direct hotspot SSID: `CatPlay-` plus 8 lowercase hex chars
/// (4 random bytes). Always 16 bytes, within the 32-byte SSID limit.
fn wifi_direct_ssid_from_random(bytes: [u8; 4]) -> String {
    format!("CatPlay-{}", hex_lower(&bytes))
}

/// Hotspot SSIDs are 1-32 bytes of printable ASCII (space through `~`).
pub fn validate_wifi_direct_ssid(ssid: &str) -> io::Result<()> {
    if !(1..=32).contains(&ssid.len()) || !ssid.bytes().all(|b| (32..=126).contains(&b)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "hotspot SSID must be 1-32 printable ASCII bytes",
        ));
    }
    Ok(())
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Fills `N` bytes from the OS random source (`getrandom` on Windows,
/// `/dev/urandom` elsewhere).
fn random_bytes<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0u8; N];
    #[cfg(windows)]
    getrandom::getrandom(&mut bytes)
        .map_err(|e| io::Error::other(format!("OS random generation failed: {e}")))?;
    #[cfg(not(windows))]
    {
        use std::io::Read;
        fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    }
    Ok(bytes)
}

fn reject_symlink(path: &Path, kind: &str) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{kind} must not be a symlink"),
        ));
    }
    Ok(())
}

fn read_private_file(path: &Path) -> io::Result<Vec<u8>> {
    reject_symlink(path, "state file")?;
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "state file must be a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "state file must be private (0600)",
            ));
        }
    }
    fs::read(path)
}

fn write_private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("missing parent"))?;
    ensure_private_dir_path(parent)?;
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "state file must not be a symlink",
            ));
        }
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "state file must be a regular file",
            ));
        }
    }
    let tmp = parent.join(format!(
        ".{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("state")
    ));
    {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        let _ = fs::remove_file(path);
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "state file must be a regular file after rename",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            let _ = fs::remove_file(path);
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "state file must be private (0600)",
            ));
        }
    }
    sync_dir(parent)?;
    Ok(())
}

fn ensure_private_dir_path(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "state directory must not be a symlink",
                ));
            }
            if !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "state path is not a directory",
                ));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(path)?;
            let meta = fs::symlink_metadata(path)?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "state directory must not be a symlink",
                ));
            }
        }
        Err(err) => return Err(err),
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "state directory must not be a symlink",
            ));
        }
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            let meta = fs::symlink_metadata(path)?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "state directory must not be a symlink",
                ));
            }
        }
        let meta = fs::symlink_metadata(path)?;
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

    #[test]
    fn explicit_peer_persistence_and_reset_are_separate_from_cache() {
        let dir = temp_dir();
        let state = WirelessIdentityPaths::new(&dir);
        assert_eq!(state.load_selected_peer().unwrap(), None);
        state.save_selected_peer(0x123456789abc).unwrap();
        assert_eq!(state.load_selected_peer().unwrap(), Some(0x123456789abc));
        assert!(!state.bt_last_connect().exists());
        state.save_selected_peer(0x223456789abc).unwrap();
        assert_eq!(state.load_selected_peer().unwrap(), Some(0x223456789abc));
        for invalid in [0, 0x1123456789abc, 0x113456789abc] {
            assert!(state.save_selected_peer(invalid).is_err());
        }
        state.forget_selected_peer().unwrap();
        assert_eq!(state.load_selected_peer().unwrap(), None);
        state.save_selected_peer(0x123456789abc).unwrap();
        state.reset().unwrap();
        assert_eq!(state.load_selected_peer().unwrap(), None);
        fs::remove_dir_all(dir).unwrap();
    }


    #[test]
    fn independent_receiver_state_directories_do_not_share_credentials() {
        let dir_a = temp_dir();
        let dir_b = temp_dir();
        let a = WirelessIdentityPaths::new(&dir_a);
        let b = WirelessIdentityPaths::new(&dir_b);
        assert_ne!(a.dir(), b.dir());
        assert_ne!(a.homekit_db(), b.homekit_db());
        assert_ne!(a.wifi_secret(), b.wifi_secret());
        assert_ne!(a.bt_last_connect(), b.bt_last_connect());

        // Writing one logical receiver's Wi-Fi secret must not create or
        // change the other's. Use fixed values so the test is deterministic.
        a.save_wifi_passphrase("aaaaaaaaaaaaaaaa").unwrap();
        assert_eq!(a.load_wifi_passphrase().unwrap().as_deref(), Some("aaaaaaaaaaaaaaaa"));
        assert!(!b.wifi_secret().exists());
        assert_eq!(b.load_wifi_passphrase().unwrap(), None);
        b.save_wifi_passphrase("bbbbbbbbbbbbbbbb").unwrap();
        assert_eq!(b.load_wifi_passphrase().unwrap().as_deref(), Some("bbbbbbbbbbbbbbbb"));

        a.save_selected_peer(0x123456789abc).unwrap();
        b.save_selected_peer(0x223456789abc).unwrap();
        assert_eq!(a.load_selected_peer().unwrap(), Some(0x123456789abc));
        assert_eq!(b.load_selected_peer().unwrap(), Some(0x223456789abc));

        // Separate HomeKit pairing stores, as required for unrelated phones.
        write_private_file(&a.homekit_db(), b"pairing-a").unwrap();
        write_private_file(&b.homekit_db(), b"pairing-b").unwrap();

        // Forget/reset are scoped to one receiver and never leak across.
        a.forget_selected_peer().unwrap();
        assert_eq!(a.load_selected_peer().unwrap(), None);
        assert_eq!(b.load_selected_peer().unwrap(), Some(0x223456789abc));
        a.reset().unwrap();
        assert!(!a.wifi_secret().exists());
        assert!(!a.homekit_db().exists());
        assert_eq!(a.load_selected_peer().unwrap(), None);
        assert_eq!(read_private_file(&b.wifi_secret()).unwrap(), b"bbbbbbbbbbbbbbbb");
        assert_eq!(read_private_file(&b.homekit_db()).unwrap(), b"pairing-b");
        assert_eq!(b.load_selected_peer().unwrap(), Some(0x223456789abc));

        fs::remove_dir_all(dir_a).unwrap();
        fs::remove_dir_all(dir_b).unwrap();
    }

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

    #[test]
    fn hotspot_ssid_format_is_prefixed_hex_within_limit() {
        let ssid = wifi_direct_ssid_from_random([0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(ssid, "CatPlay-deadbeef");
        assert_eq!(ssid.len(), 16);
        validate_wifi_direct_ssid(&ssid).unwrap();
        assert!(ssid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
    }

    #[test]
    fn hotspot_ssid_validation_bounds() {
        validate_wifi_direct_ssid("a").unwrap();
        validate_wifi_direct_ssid(&"x".repeat(32)).unwrap();
        validate_wifi_direct_ssid("My Hotspot!").unwrap();
        assert!(validate_wifi_direct_ssid("").is_err());
        assert!(validate_wifi_direct_ssid(&"x".repeat(33)).is_err());
        assert!(validate_wifi_direct_ssid("bad\nname").is_err());
        assert!(validate_wifi_direct_ssid("caf\u{e9}").is_err());
    }

    #[test]
    fn blank_hotspot_selection_generates_and_persists_ssid() {
        let dir = temp_dir();
        let paths = WirelessIdentityPaths::new(&dir);
        assert!(paths.load_wifi_direct_ssid().unwrap().is_none());
        let generated = paths.ssid_for_hotspot_selection("").unwrap().unwrap();
        assert!(generated.starts_with("CatPlay-"));
        assert_eq!(generated.len(), 16);
        validate_wifi_direct_ssid(&generated).unwrap();
        // Persisted, so a later load (restart) returns the same name.
        assert_eq!(paths.load_wifi_direct_ssid().unwrap().as_deref(), Some(generated.as_str()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(paths.wifi_direct_ssid_file()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // Reselecting a blank field reuses the persisted name, no rotation.
        let again = paths.ssid_for_hotspot_selection("   ").unwrap().unwrap();
        assert_eq!(again, generated);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn manual_hotspot_ssid_is_preserved_without_writing_state() {
        let dir = temp_dir();
        let paths = WirelessIdentityPaths::new(&dir);
        assert_eq!(paths.ssid_for_hotspot_selection("MyLab").unwrap(), None);
        assert!(!paths.wifi_direct_ssid_file().exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn invalid_persisted_hotspot_ssid_is_rejected() {
        let dir = temp_dir();
        let paths = WirelessIdentityPaths::new(&dir);
        write_private_file(&paths.wifi_direct_ssid_file(), b"bad\x01name").unwrap();
        assert!(paths.load_wifi_direct_ssid().is_err());
        assert!(paths.ssid_for_hotspot_selection("").is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reset_removes_persisted_hotspot_ssid() {
        let dir = temp_dir();
        let paths = WirelessIdentityPaths::new(&dir);
        paths.ssid_for_hotspot_selection("").unwrap();
        assert!(paths.wifi_direct_ssid_file().exists());
        paths.reset().unwrap();
        assert!(!paths.wifi_direct_ssid_file().exists());
        fs::remove_dir_all(dir).unwrap();
    }    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_state_dir() {
        use std::os::unix::fs::symlink;
        let root = temp_dir();
        let real = root.join("real");
        fs::create_dir_all(&real).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();
        let link = root.join("link");
        symlink(&real, &link).unwrap();
        let paths = WirelessIdentityPaths::new(&link);
        let err = paths.ensure_private_dir().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_state_files() {
        use std::os::unix::fs::symlink;
        let dir = temp_dir();
        let outside = dir.join("outside-secret");
        fs::write(&outside, b"abcdefghijklmnop").unwrap();
        let paths = WirelessIdentityPaths::new(&dir);
        symlink(&outside, paths.wifi_secret()).unwrap();
        let err = paths.load_wifi_passphrase().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        let err = paths.save_wifi_passphrase("abcdefghijklmnop").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_parent_dir_for_writes() {
        use std::os::unix::fs::symlink;
        let root = temp_dir();
        let real = root.join("real");
        fs::create_dir_all(&real).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();
        let link = root.join("link");
        symlink(&real, &link).unwrap();
        let paths = WirelessIdentityPaths::new(&link);
        let err = paths.save_wifi_passphrase("abcdefghijklmnop").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        // Ensure it did not write through the symlink.
        assert!(!real.join("wifi_wpa2_psk").exists());
        fs::remove_dir_all(root).unwrap();
    }
}
