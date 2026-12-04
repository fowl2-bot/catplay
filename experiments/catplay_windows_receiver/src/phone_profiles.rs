//! Named paired-phone profiles and per-phone display/audio preferences.
//!
//! Builds on #554's single remembered peer by keeping Bluetooth identity mapping
//! inside `STATE_DIR/phone-profiles.json` and storing each phone's non-secret
//! `DesktopSettings` in `STATE_DIR/phone-profile-<id>.json`. WLAN passphrases
//! and automatic microphone consent are never persisted here.

use std::{
    collections::HashSet,
    error::Error,
    fs,
    io,
    path::{Path, PathBuf},
};

use catplay_carplay_rx_gadget::WirelessIdentityPaths;
use catplay_desktop::settings::{self, DesktopSettings};

pub const STORE_VERSION: u64 = 1;
pub const STORE_FILE_NAME: &str = "phone-profiles.json";
pub const MIGRATED_DEFAULT_NAME: &str = "Migrated iPhone";
pub const MAX_PROFILE_NAME_LEN: usize = 64;
pub const MAX_PROFILES: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhoneProfile {
    pub id: String,
    pub name: String,
    pub peer_address: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhoneProfileStore {
    version: u64,
    next_id: u64,
    active_profile_id: Option<String>,
    profiles: Vec<PhoneProfile>,
}

impl PhoneProfileStore {
    pub fn empty() -> Self {
        Self {
            version: STORE_VERSION,
            next_id: 1,
            active_profile_id: None,
            profiles: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairedPeer {
    pub name: String,
    pub address: u64,
    pub phone_class: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedProfile {
    pub profile_id: String,
    pub profile_name: String,
    pub peer_address: u64,
    pub mac: macaddr::MacAddr6,
    pub settings_path: Option<PathBuf>,
    pub settings: DesktopSettings,
    pub migrated_from_single_peer: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadOutcome {
    Loaded(PhoneProfileStore),
    Migrated(PhoneProfileStore),
    Empty,
    InvalidLegacyPeer,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProfileSwitchImpact {
    pub peer_changed: bool,
    pub display_negotiation_changed: bool,
    pub audio_input_changed: bool,
    pub audio_output_changed: bool,
    pub reconnect_required: bool,
}

pub fn validate_profile_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Phone profile name must not be empty".into());
    }
    if trimmed.chars().count() > MAX_PROFILE_NAME_LEN {
        return Err(format!(
            "Phone profile name exceeds {MAX_PROFILE_NAME_LEN} characters"
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err("Phone profile name must not contain control characters".into());
    }
    if trimmed.starts_with("--") {
        return Err("Phone profile name must not begin with '--'".into());
    }
    Ok(trimmed.to_owned())
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn sanitize_bluetooth_name(raw: &str) -> String {
    let mut cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();
    cleaned = cleaned.trim().to_owned();
    while cleaned.starts_with("--") {
        cleaned = cleaned.trim_start_matches('-').trim().to_owned();
    }
    if cleaned.chars().count() > MAX_PROFILE_NAME_LEN {
        cleaned = cleaned
            .chars()
            .take(MAX_PROFILE_NAME_LEN)
            .collect::<String>()
            .trim()
            .to_owned();
        while cleaned.starts_with("--") {
            cleaned = cleaned.trim_start_matches('-').trim().to_owned();
        }
    }
    if cleaned.is_empty() {
        "iPhone".to_owned()
    } else {
        cleaned
    }
}

pub fn same_profile_name(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

pub fn validate_profile_id(id: &str) -> Result<u64, String> {
    let rest = id
        .strip_prefix('p')
        .ok_or_else(|| "invalid phone profile ID".to_owned())?;
    let num: u64 = rest
        .parse()
        .map_err(|_| "invalid phone profile ID".to_owned())?;
    if num == 0 || rest != num.to_string() {
        return Err("invalid phone profile ID".into());
    }
    Ok(num)
}

pub fn validate_peer_address(raw: u64) -> Result<(), String> {
    if raw == 0 || raw >> 48 != 0 || raw.to_be_bytes()[2] & 1 != 0 {
        return Err("invalid Classic peer address".into());
    }
    Ok(())
}

#[cfg(test)]
fn mac_from_raw(raw: u64) -> Result<macaddr::MacAddr6, String> {
    validate_peer_address(raw)?;
    let b = raw.to_be_bytes();
    Ok(macaddr::MacAddr6::new(b[2], b[3], b[4], b[5], b[6], b[7]))
}

pub fn store_path(state: &WirelessIdentityPaths) -> PathBuf {
    state.dir().join(STORE_FILE_NAME)
}

pub fn profile_settings_path(state: &WirelessIdentityPaths, profile_id: &str) -> PathBuf {
    state.dir().join(format!("phone-profile-{profile_id}.json"))
}

fn unique_profile_name(
    base: &str,
    existing: &[PhoneProfile],
    self_id: Option<&str>,
) -> String {
    let collides = |candidate: &str| {
        existing
            .iter()
            .any(|p| Some(p.id.as_str()) != self_id && same_profile_name(&p.name, candidate))
    };
    if !collides(base) {
        return base.to_owned();
    }
    for suffix_num in 2usize.. {
        let suffix = format!(" ({suffix_num})");
        let max_base_chars = MAX_PROFILE_NAME_LEN.saturating_sub(suffix.chars().count());
        let truncated: String = base.chars().take(max_base_chars).collect();
        let trimmed = truncated.trim_end();
        let prefix = if trimmed.is_empty() { "iPhone" } else { trimmed };
        let candidate = format!("{prefix}{suffix}");
        if !collides(&candidate) {
            return candidate;
        }
    }
    unreachable!("unbounded profile name suffix counter")
}

fn parse_store(bytes: &[u8]) -> Result<PhoneProfileStore, String> {
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|e| format!("invalid phone profiles store: {e}"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| "phone profiles store must be a JSON object".to_owned())?;
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "version" | "next_id" | "active_profile_id" | "profiles"
        ) {
            return Err(format!("unsupported key in phone profiles store: {key}"));
        }
    }
    let version = obj
        .get("version")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| "missing phone profiles store version".to_owned())?;
    if version != STORE_VERSION {
        return Err(format!("unsupported phone profiles store version: {version}"));
    }
    let next_id = obj
        .get("next_id")
        .and_then(|v| v.as_u64())
        .filter(|&n| n >= 1)
        .ok_or_else(|| "invalid phone profiles next_id".to_owned())?;
    let active_profile_id = match obj.get("active_profile_id") {
        Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(id)) => {
            validate_profile_id(id)?;
            Some(id.clone())
        }
        _ => return Err("invalid active_profile_id in phone profiles store".into()),
    };
    let arr = obj
        .get("profiles")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "phone profiles store profiles must be an array".to_owned())?;
    if arr.len() > MAX_PROFILES {
        return Err("phone profiles store exceeds maximum profile count".into());
    }

    let mut profiles = Vec::with_capacity(arr.len());
    let mut seen_ids = HashSet::new();
    let mut seen_names = HashSet::new();
    let mut seen_addrs = HashSet::new();
    for item in arr {
        let p = item
            .as_object()
            .ok_or_else(|| "phone profile entry must be a JSON object".to_owned())?;
        for key in p.keys() {
            if !matches!(key.as_str(), "id" | "name" | "peer_address") {
                return Err(format!("unsupported phone profile field: {key}"));
            }
        }
        let id = p
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "phone profile missing id".to_owned())?
            .to_owned();
        let id_num = validate_profile_id(&id)?;
        if id_num >= next_id {
            return Err("phone profile id must be smaller than next_id".into());
        }
        if !seen_ids.insert(id.clone()) {
            return Err("duplicate phone profile id".into());
        }
        let raw_name = p
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "phone profile missing name".to_owned())?;
        let name = validate_profile_name(raw_name)?;
        if !seen_names.insert(name.to_lowercase()) {
            return Err("duplicate phone profile name".into());
        }
        let peer_address = p
            .get("peer_address")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| "phone profile missing peer_address".to_owned())?;
        validate_peer_address(peer_address)?;
        if !seen_addrs.insert(peer_address) {
            return Err("duplicate phone profile peer address".into());
        }
        profiles.push(PhoneProfile {
            id,
            name,
            peer_address,
        });
    }
    if let Some(ref active) = active_profile_id {
        if !seen_ids.contains(active) {
            return Err("active_profile_id does not match any saved profile".into());
        }
    }
    Ok(PhoneProfileStore {
        version,
        next_id,
        active_profile_id,
        profiles,
    })
}

fn store_to_bytes(store: &PhoneProfileStore) -> Result<Vec<u8>, Box<dyn Error>> {
    let entries: Vec<serde_json::Value> = store
        .profiles
        .iter()
        .map(|p| {
            serde_json::json!({
                "id": p.id,
                "name": p.name,
                "peer_address": p.peer_address,
            })
        })
        .collect();
    let mut bytes = serde_json::to_vec_pretty(&serde_json::json!({
        "version": store.version,
        "next_id": store.next_id,
        "active_profile_id": store.active_profile_id,
        "profiles": entries,
    }))?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn verify_private_regular_meta(path: &Path, meta: &fs::Metadata) -> io::Result<()> {
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing symlinked file: {}", path.display()),
        ));
    }
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("expected regular file: {}", path.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("state file must be private (0600): {}", path.display()),
            ));
        }
    }
    Ok(())
}

fn read_private_regular_file(path: &Path) -> io::Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path)?;
    verify_private_regular_meta(path, &meta)?;
    fs::read(path)
}

fn load_profile_settings(path: &Path) -> Result<DesktopSettings, Box<dyn Error>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => verify_private_regular_meta(path, &meta)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(DesktopSettings::default()),
        Err(e) => return Err(e.into()),
    }
    Ok(settings::load_settings_or_default(path)?)
}

fn load_legacy_settings(legacy_path: Option<&Path>) -> Result<DesktopSettings, Box<dyn Error>> {
    let Some(path) = legacy_path else {
        return Ok(DesktopSettings::default());
    };
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "legacy settings file must not be a symlink",
                )
                .into());
            }
            if !meta.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "legacy settings path must be a regular file",
                )
                .into());
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(DesktopSettings::default()),
        Err(e) => return Err(e.into()),
    }
    Ok(settings::load_settings_or_default(path)?)
}

fn remove_private_file(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
            fs::remove_file(path)?;
            #[cfg(unix)]
            if let Some(parent) = path.parent() {
                let dir = fs::File::open(parent)?;
                dir.sync_all()?;
            }
            Ok(())
        }
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "state file must be a regular file",
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn save_store(
    state: &WirelessIdentityPaths,
    store: &PhoneProfileStore,
) -> Result<(), Box<dyn Error>> {
    state.ensure_private_dir()?;
    let bytes = store_to_bytes(store)?;
    parse_store(&bytes)?;
    settings::atomic_save(&store_path(state), &bytes)?;
    Ok(())
}

pub fn load_store_with_migration(
    state: &WirelessIdentityPaths,
    legacy_settings_path: Option<&Path>,
    paired_hint: &[PairedPeer],
) -> Result<LoadOutcome, Box<dyn Error>> {
    state.ensure_private_dir()?;
    let path = store_path(state);
    match fs::symlink_metadata(&path) {
        Ok(_) => {
            let bytes = read_private_regular_file(&path)?;
            let store = parse_store(&bytes)?;
            return Ok(LoadOutcome::Loaded(store));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }

    let raw_addr = match state.load_selected_peer() {
        Ok(Some(raw)) => raw,
        Ok(None) => return Ok(LoadOutcome::Empty),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => {
            return Ok(LoadOutcome::InvalidLegacyPeer);
        }
        Err(e) => return Err(e.into()),
    };
    validate_peer_address(raw_addr)?;

    let name = paired_hint
        .iter()
        .find(|p| p.address == raw_addr)
        .map(|p| sanitize_bluetooth_name(&p.name))
        .unwrap_or_else(|| MIGRATED_DEFAULT_NAME.to_owned());
    let profile_id = "p1".to_owned();
    let legacy_settings = load_legacy_settings(legacy_settings_path)?;
    settings::save_settings(&profile_settings_path(state, &profile_id), &legacy_settings)?;

    let store = PhoneProfileStore {
        version: STORE_VERSION,
        next_id: 2,
        active_profile_id: Some(profile_id.clone()),
        profiles: vec![PhoneProfile {
            id: profile_id,
            name,
            peer_address: raw_addr,
        }],
    };
    save_store(state, &store)?;
    Ok(LoadOutcome::Migrated(store))
}

fn ensure_existing_private_dir_readonly(state: &WirelessIdentityPaths) -> Result<bool, Box<dyn Error>> {
    match fs::symlink_metadata(state.dir()) {
        Ok(_) => {
            state.ensure_private_dir()?;
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

pub fn list_profiles_readonly(
    state: &WirelessIdentityPaths,
) -> Result<Vec<(String, bool)>, Box<dyn Error>> {
    if !ensure_existing_private_dir_readonly(state)? {
        return Ok(Vec::new());
    }
    let path = store_path(state);
    match fs::symlink_metadata(&path) {
        Ok(_) => {
            let bytes = read_private_regular_file(&path)?;
            let store = parse_store(&bytes)?;
            return Ok(store
                .profiles
                .iter()
                .map(|p| {
                    let active = store.active_profile_id.as_deref() == Some(p.id.as_str());
                    (p.name.clone(), active)
                })
                .collect());
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    match state.load_selected_peer() {
        Ok(Some(_)) => Ok(vec![(MIGRATED_DEFAULT_NAME.to_owned(), true)]),
        Ok(None) => Ok(Vec::new()),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn lookup_profile_peer_address_readonly(
    state: &WirelessIdentityPaths,
    profile_name: &str,
) -> Result<u64, Box<dyn Error>> {
    let wanted = validate_profile_name(profile_name)?;
    if !ensure_existing_private_dir_readonly(state)? {
        return Err(format!("Saved phone profile '{wanted}' not found").into());
    }
    let path = store_path(state);
    match fs::symlink_metadata(&path) {
        Ok(_) => {
            let bytes = read_private_regular_file(&path)?;
            let store = parse_store(&bytes)?;
            let profile = store
                .profiles
                .iter()
                .find(|p| same_profile_name(&p.name, &wanted))
                .ok_or_else(|| format!("Saved phone profile '{wanted}' not found"))?;
            return Ok(profile.peer_address);
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    match state.load_selected_peer() {
        Ok(Some(raw)) if same_profile_name(&wanted, MIGRATED_DEFAULT_NAME) => Ok(raw),
        Ok(_) => Err(format!("Saved phone profile '{wanted}' not found").into()),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => {
            Err(format!("Saved phone profile '{wanted}' not found").into())
        }
        Err(e) => Err(e.into()),
    }
}

pub fn forget_active_profile(
    state: &WirelessIdentityPaths,
) -> Result<Option<String>, Box<dyn Error>> {
    state.ensure_private_dir()?;
    let path = store_path(state);
    let removed = match fs::symlink_metadata(&path) {
        Ok(_) => {
            let bytes = read_private_regular_file(&path)?;
            let mut store = parse_store(&bytes)?;
            if let Some(active_id) = store.active_profile_id.take() {
                if let Some(idx) = store.profiles.iter().position(|p| p.id == active_id) {
                    let removed = store.profiles.remove(idx);
                    remove_private_file(&profile_settings_path(state, &removed.id))?;
                    save_store(state, &store)?;
                    Some(removed.name)
                } else {
                    save_store(state, &store)?;
                    None
                }
            } else {
                None
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    state.forget_selected_peer()?;
    Ok(removed)
}

pub fn forget_profile_by_name(
    state: &WirelessIdentityPaths,
    name: &str,
) -> Result<String, Box<dyn Error>> {
    let wanted = validate_profile_name(name)?;
    state.ensure_private_dir()?;
    let path = store_path(state);
    match fs::symlink_metadata(&path) {
        Ok(_) => {
            let bytes = read_private_regular_file(&path)?;
            let mut store = parse_store(&bytes)?;
            let idx = store
                .profiles
                .iter()
                .position(|p| same_profile_name(&p.name, &wanted))
                .ok_or_else(|| format!("Saved phone profile '{wanted}' not found"))?;
            let removed = store.profiles.remove(idx);
            let was_active = store.active_profile_id.as_deref() == Some(removed.id.as_str());
            if was_active {
                store.active_profile_id = None;
            }
            remove_private_file(&profile_settings_path(state, &removed.id))?;
            save_store(state, &store)?;
            if was_active {
                state.forget_selected_peer()?;
            }
            Ok(removed.name)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Ok(Some(_)) = state.load_selected_peer() {
                if same_profile_name(&wanted, MIGRATED_DEFAULT_NAME) {
                    state.forget_selected_peer()?;
                    return Ok(MIGRATED_DEFAULT_NAME.to_owned());
                }
            }
            Err(format!("Saved phone profile '{wanted}' not found").into())
        }
        Err(e) => Err(e.into()),
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn resolve_phone_profile<V, P>(
    state: Option<&WirelessIdentityPaths>,
    legacy_settings_path: Option<&Path>,
    options: &crate::lan::PeerOptions,
    paired_devices: &[PairedPeer],
    mut verify_fn: V,
    mut pick_fn: P,
) -> Result<ResolvedProfile, Box<dyn Error>>
where
    V: FnMut(&PairedPeer) -> Result<macaddr::MacAddr6, Box<dyn Error>>,
    P: FnMut(&[&PairedPeer]) -> Result<usize, Box<dyn Error>>,
{
    if options.forget {
        let state = state.ok_or("--forget-phone requires --state-dir")?;
        if let Some(removed_name) = forget_active_profile(state)? {
            println!("Forgot phone profile '{removed_name}'; pairing identity unchanged");
        } else {
            println!("Remembered phone forgotten; pairing identity unchanged");
        }
    }

    if let Some(ref target_name) = options.select_profile {
        let state = state.ok_or("--phone requires --state-dir")?;
        let wanted = validate_profile_name(target_name)?;
        let (mut store, migrated_from_single_peer) =
            match load_store_with_migration(state, legacy_settings_path, paired_devices)? {
                LoadOutcome::Loaded(s) => (s, false),
                LoadOutcome::Migrated(s) => (s, true),
                LoadOutcome::Empty | LoadOutcome::InvalidLegacyPeer => {
                    return Err(format!("Saved phone profile '{wanted}' not found").into());
                }
            };
        let idx = store
            .profiles
            .iter()
            .position(|p| same_profile_name(&p.name, &wanted))
            .ok_or_else(|| format!("Saved phone profile '{wanted}' not found"))?;
        let peer_address = store.profiles[idx].peer_address;
        let profile_name = store.profiles[idx].name.clone();
        let peer = paired_devices
            .iter()
            .find(|p| p.address == peer_address)
            .ok_or_else(|| {
                format!(
                    "Saved phone profile '{profile_name}' is no longer paired in Windows Bluetooth settings"
                )
            })?;
        let mac = verify_fn(peer).map_err(|_| -> Box<dyn Error> {
            format!("Saved phone profile '{profile_name}' could not be verified as paired").into()
        })?;
        let profile_id = store.profiles[idx].id.clone();
        store.active_profile_id = Some(profile_id.clone());
        save_store(state, &store)?;
        state.save_selected_peer(peer_address)?;
        let settings_path = profile_settings_path(state, &profile_id);
        let settings = load_profile_settings(&settings_path)?;
        println!("Using phone profile: {profile_name}");
        return Ok(ResolvedProfile {
            profile_id,
            profile_name,
            peer_address,
            mac,
            settings_path: Some(settings_path),
            settings,
            migrated_from_single_peer,
        });
    }

    let mut migrated_from_single_peer = false;
    let mut loaded_store: Option<PhoneProfileStore> = None;

    if !options.choose && !options.forget {
        if let Some(state) = state {
            match load_store_with_migration(state, legacy_settings_path, paired_devices)? {
                LoadOutcome::Loaded(mut store) => {
                    if let Some(active_id) = store.active_profile_id.clone() {
                        if let Some(idx) = store.profiles.iter().position(|p| p.id == active_id) {
                            let peer_addr = store.profiles[idx].peer_address;
                            let verified = paired_devices
                                .iter()
                                .find(|p| p.address == peer_addr)
                                .and_then(|peer| verify_fn(peer).ok().map(|mac| (peer, mac)));
                            if let Some((peer, mac)) = verified {
                                if store.profiles[idx].name == MIGRATED_DEFAULT_NAME {
                                    let upgraded = unique_profile_name(
                                        &sanitize_bluetooth_name(&peer.name),
                                        &store.profiles,
                                        Some(&active_id),
                                    );
                                    store.profiles[idx].name = upgraded;
                                    save_store(state, &store)?;
                                }
                                state.save_selected_peer(peer_addr)?;
                                let profile = &store.profiles[idx];
                                let settings_path = profile_settings_path(state, &profile.id);
                                let settings = load_profile_settings(&settings_path)?;
                                println!("Using phone profile: {}", profile.name);
                                return Ok(ResolvedProfile {
                                    profile_id: profile.id.clone(),
                                    profile_name: profile.name.clone(),
                                    peer_address: profile.peer_address,
                                    mac,
                                    settings_path: Some(settings_path),
                                    settings,
                                    migrated_from_single_peer: false,
                                });
                            }
                            eprintln!(
                                "Saved phone profile '{}' is no longer paired; explicit selection required",
                                store.profiles[idx].name
                            );
                        }
                    }
                    loaded_store = Some(store);
                }
                LoadOutcome::Migrated(store) => {
                    migrated_from_single_peer = true;
                    if let Some(active_id) = store.active_profile_id.clone() {
                        if let Some(idx) = store.profiles.iter().position(|p| p.id == active_id) {
                            let peer_addr = store.profiles[idx].peer_address;
                            let verified = paired_devices
                                .iter()
                                .find(|p| p.address == peer_addr)
                                .and_then(|peer| verify_fn(peer).ok().map(|mac| (peer, mac)));
                            if let Some((_, mac)) = verified {
                                state.save_selected_peer(peer_addr)?;
                                let profile = &store.profiles[idx];
                                let settings_path = profile_settings_path(state, &profile.id);
                                let settings = load_profile_settings(&settings_path)?;
                                println!("Using phone profile: {}", profile.name);
                                return Ok(ResolvedProfile {
                                    profile_id: profile.id.clone(),
                                    profile_name: profile.name.clone(),
                                    peer_address: profile.peer_address,
                                    mac,
                                    settings_path: Some(settings_path),
                                    settings,
                                    migrated_from_single_peer: true,
                                });
                            }
                            eprintln!(
                                "Saved phone profile '{}' is no longer paired; explicit selection required",
                                store.profiles[idx].name
                            );
                        }
                    }
                    loaded_store = Some(store);
                }
                LoadOutcome::Empty => {
                    loaded_store = Some(PhoneProfileStore::empty());
                }
                LoadOutcome::InvalidLegacyPeer => {
                    eprintln!("Invalid remembered peer; explicit selection required");
                    loaded_store = Some(PhoneProfileStore::empty());
                }
            }
        }
    }

    let candidates: Vec<&PairedPeer> = paired_devices
        .iter()
        .filter(|p| options.all_paired || p.phone_class)
        .collect();
    if candidates.is_empty() {
        return Err(
            "No paired Classic phone-class devices. Pair your iPhone, or use --all-paired-peers if its class is reported incorrectly."
                .into(),
        );
    }

    let index = pick_fn(&candidates)?;
    let peer = *candidates
        .get(index)
        .ok_or("Invalid phone selection")?;
    let mac = verify_fn(peer)?;

    if let Some(state) = state {
        let mut store = match loaded_store {
            Some(s) => s,
            None => match load_store_with_migration(state, legacy_settings_path, paired_devices)? {
                LoadOutcome::Loaded(s) => s,
                LoadOutcome::Migrated(s) => {
                    migrated_from_single_peer = true;
                    s
                }
                LoadOutcome::Empty | LoadOutcome::InvalidLegacyPeer => PhoneProfileStore::empty(),
            },
        };

        if let Some(idx) = store
            .profiles
            .iter()
            .position(|p| p.peer_address == peer.address)
        {
            if let Some(ref explicit_name) = options.profile_name {
                let validated = validate_profile_name(explicit_name)?;
                let self_id = store.profiles[idx].id.as_str();
                if store
                    .profiles
                    .iter()
                    .any(|p| p.id != self_id && same_profile_name(&p.name, &validated))
                {
                    return Err(format!("A phone profile named '{validated}' already exists").into());
                }
                store.profiles[idx].name = validated;
            } else if store.profiles[idx].name == MIGRATED_DEFAULT_NAME {
                let self_id = store.profiles[idx].id.clone();
                store.profiles[idx].name = unique_profile_name(
                    &sanitize_bluetooth_name(&peer.name),
                    &store.profiles,
                    Some(&self_id),
                );
            }
            let profile = store.profiles[idx].clone();
            store.active_profile_id = Some(profile.id.clone());
            let settings_path = profile_settings_path(state, &profile.id);
            let settings = load_profile_settings(&settings_path)?;
            save_store(state, &store)?;
            state.save_selected_peer(peer.address)?;
            println!("Selected phone profile saved: {}", profile.name);
            return Ok(ResolvedProfile {
                profile_id: profile.id,
                profile_name: profile.name,
                peer_address: peer.address,
                mac,
                settings_path: Some(settings_path),
                settings,
                migrated_from_single_peer,
            });
        }

        if store.profiles.len() >= MAX_PROFILES {
            return Err(
                "Maximum number of saved phone profiles reached; forget an unused profile first"
                    .into(),
            );
        }
        let name = if let Some(ref explicit_name) = options.profile_name {
            let validated = validate_profile_name(explicit_name)?;
            if store
                .profiles
                .iter()
                .any(|p| same_profile_name(&p.name, &validated))
            {
                return Err(format!("A phone profile named '{validated}' already exists").into());
            }
            validated
        } else {
            unique_profile_name(
                &sanitize_bluetooth_name(&peer.name),
                &store.profiles,
                None,
            )
        };
        let profile_id = format!("p{}", store.next_id);
        store.next_id = store
            .next_id
            .checked_add(1)
            .ok_or("Phone profile ID counter overflow")?;
        let settings_path = profile_settings_path(state, &profile_id);
        let settings = DesktopSettings::default();
        // Strict per-phone isolation: new profiles always start from default
        // display/audio preferences rather than copying another phone's file.
        settings::save_settings(&settings_path, &settings)?;
        store.profiles.push(PhoneProfile {
            id: profile_id.clone(),
            name: name.clone(),
            peer_address: peer.address,
        });
        store.active_profile_id = Some(profile_id.clone());
        save_store(state, &store)?;
        state.save_selected_peer(peer.address)?;
        println!("Selected phone profile saved: {name}");
        return Ok(ResolvedProfile {
            profile_id,
            profile_name: name,
            peer_address: peer.address,
            mac,
            settings_path: Some(settings_path),
            settings,
            migrated_from_single_peer,
        });
    }

    let settings = load_legacy_settings(legacy_settings_path)?;
    Ok(ResolvedProfile {
        profile_id: String::new(),
        profile_name: sanitize_bluetooth_name(&peer.name),
        peer_address: peer.address,
        mac,
        settings_path: legacy_settings_path.map(Path::to_path_buf),
        settings,
        migrated_from_single_peer: false,
    })
}

#[cfg(test)]
pub fn switch_impact(
    current_peer: u64,
    current_settings: &DesktopSettings,
    target_peer: u64,
    target_settings: &DesktopSettings,
) -> ProfileSwitchImpact {
    let peer_changed = current_peer != target_peer;
    let display_negotiation_changed = current_settings.display_negotiation_changed(target_settings);
    let audio_input_changed = current_settings.microphone_device != target_settings.microphone_device;
    let audio_output_changed = (current_settings.audio_backend, &current_settings.audio_device)
        != (target_settings.audio_backend, &target_settings.audio_device);
    let reconnect_required =
        peer_changed || display_negotiation_changed || audio_input_changed;
    ProfileSwitchImpact {
        peer_changed,
        display_negotiation_changed,
        audio_input_changed,
        audio_output_changed,
        reconnect_required,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lan::PeerOptions;
    use catplay_desktop::settings::{AudioBackend, SETTINGS_FILE_NAME};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TempState {
        root: PathBuf,
        state: WirelessIdentityPaths,
    }

    impl TempState {
        fn new() -> Self {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "catplay-phone-profiles-{}-{}-{n}",
                std::process::id(),
                nanos
            ));
            let state_dir = root.join("state");
            let state = WirelessIdentityPaths::new(&state_dir);
            state.ensure_private_dir().unwrap();
            Self { root, state }
        }

        fn legacy_settings_path(&self) -> PathBuf {
            self.root.join("config").join(SETTINGS_FILE_NAME)
        }
    }

    impl Drop for TempState {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn verify_any(peer: &PairedPeer) -> Result<macaddr::MacAddr6, Box<dyn Error>> {
        Ok(mac_from_raw(peer.address)?)
    }

    #[test]
    fn migrates_legacy_single_peer_and_settings_without_secrets_or_mic_opt_in() {
        let env = TempState::new();
        let legacy_addr = 0x123456789abc_u64;
        env.state.save_selected_peer(legacy_addr).unwrap();

        let legacy_path = env.legacy_settings_path();
        let mut legacy_settings = DesktopSettings::default();
        legacy_settings.display_width = 1280;
        legacy_settings.display_height = 720;
        legacy_settings.fps = 60;
        legacy_settings.microphone_device = Some("USB Desk Mic".into());
        legacy_settings.audio_device = Some("Car Speakers".into());
        settings::save_settings(&legacy_path, &legacy_settings).unwrap();

        let peers = vec![PairedPeer {
            name: "Alex's iPhone".into(),
            address: legacy_addr,
            phone_class: true,
        }];
        let resolved = resolve_phone_profile(
            Some(&env.state),
            Some(&legacy_path),
            &PeerOptions::default(),
            &peers,
            verify_any,
            |_| unreachable!("remembered peer should resolve without picker"),
        )
        .unwrap();

        assert!(resolved.migrated_from_single_peer);
        assert_eq!(resolved.profile_id, "p1");
        assert_eq!(resolved.profile_name, "Alex's iPhone");
        assert_eq!(resolved.peer_address, legacy_addr);
        assert_eq!(resolved.settings, legacy_settings);

        let store_raw = fs::read_to_string(store_path(&env.state)).unwrap();
        assert!(!store_raw.contains("password"));
        assert!(!store_raw.contains("microphone_enabled"));

        let profile_path = profile_settings_path(&env.state, "p1");
        let profile_raw = fs::read_to_string(&profile_path).unwrap();
        assert!(!profile_raw.contains("microphone_enabled"));
        assert!(!profile_raw.contains("password"));
        // Legacy global settings remain intact for rollback.
        assert_eq!(
            settings::load_settings(&legacy_path).unwrap(),
            legacy_settings
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let store_mode = fs::metadata(store_path(&env.state))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let prof_mode = fs::metadata(&profile_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(store_mode, 0o600);
            assert_eq!(prof_mode, 0o600);
        }

        // Second load uses existing phone-profiles.json and is idempotent.
        let second = resolve_phone_profile(
            Some(&env.state),
            Some(&legacy_path),
            &PeerOptions::default(),
            &peers,
            verify_any,
            |_| unreachable!(),
        )
        .unwrap();
        assert!(!second.migrated_from_single_peer);
        assert_eq!(second.profile_id, "p1");
        assert_eq!(second.settings, legacy_settings);
    }

    #[test]
    fn isolates_per_phone_preferences_and_switches_by_name() {
        let env = TempState::new();
        let peers = vec![
            PairedPeer {
                name: "Work iPhone".into(),
                address: 0x021122334455,
                phone_class: true,
            },
            PairedPeer {
                name: "Personal iPhone".into(),
                address: 0x02aabbccddee,
                phone_class: true,
            },
        ];

        // Pick phone A ("Work iPhone") and customize its display/audio preferences.
        let phone_a = resolve_phone_profile(
            Some(&env.state),
            None,
            &PeerOptions::default(),
            &peers,
            verify_any,
            |candidates| {
                assert_eq!(candidates.len(), 2);
                Ok(0)
            },
        )
        .unwrap();
        assert_eq!(phone_a.profile_name, "Work iPhone");
        let mut a_settings = phone_a.settings.clone();
        a_settings.display_width = 1600;
        a_settings.display_height = 900;
        a_settings.fps = 60;
        a_settings.audio_backend = AudioBackend::SystemDefault;
        a_settings.audio_device = Some("Studio Monitors".into());
        a_settings.microphone_device = Some("Headset Mic".into());
        settings::save_settings(phone_a.settings_path.as_ref().unwrap(), &a_settings).unwrap();

        // Pick phone B with explicit --choose-phone and custom --profile-name.
        let phone_b = resolve_phone_profile(
            Some(&env.state),
            None,
            &PeerOptions {
                choose: true,
                profile_name: Some("Weekend Car".into()),
                ..PeerOptions::default()
            },
            &peers,
            verify_any,
            |_| Ok(1),
        )
        .unwrap();
        assert_eq!(phone_b.profile_name, "Weekend Car");
        // Phone B starts from defaults, never inheriting Phone A's preferences.
        assert_eq!(phone_b.settings, DesktopSettings::default());

        let mut b_settings = phone_b.settings.clone();
        b_settings.display_width = 1024;
        b_settings.display_height = 600;
        b_settings.volume_percent = 55;
        settings::save_settings(phone_b.settings_path.as_ref().unwrap(), &b_settings).unwrap();

        // Switch back to Phone A by name: verifies isolation both ways.
        let back_to_a = resolve_phone_profile(
            Some(&env.state),
            None,
            &PeerOptions {
                select_profile: Some("work iphone".into()),
                ..PeerOptions::default()
            },
            &peers,
            verify_any,
            |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(back_to_a.peer_address, 0x021122334455);
        assert_eq!(back_to_a.settings, a_settings);

        let back_to_b = resolve_phone_profile(
            Some(&env.state),
            None,
            &PeerOptions {
                select_profile: Some("Weekend Car".into()),
                ..PeerOptions::default()
            },
            &peers,
            verify_any,
            |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(back_to_b.peer_address, 0x02aabbccddee);
        assert_eq!(back_to_b.settings, b_settings);
    }

    #[test]
    fn deleted_or_unpaired_peer_never_substitutes_another_saved_phone() {
        let env = TempState::new();
        let peer_a = PairedPeer {
            name: "Phone A".into(),
            address: 0x021122334455,
            phone_class: true,
        };
        let peer_b = PairedPeer {
            name: "Phone B".into(),
            address: 0x02aabbccddee,
            phone_class: true,
        };
        resolve_phone_profile(
            Some(&env.state),
            None,
            &PeerOptions::default(),
            &[peer_a.clone(), peer_b.clone()],
            verify_any,
            |_| Ok(0),
        )
        .unwrap();
        resolve_phone_profile(
            Some(&env.state),
            None,
            &PeerOptions {
                choose: true,
                ..PeerOptions::default()
            },
            &[peer_a.clone(), peer_b.clone()],
            verify_any,
            |_| Ok(1),
        )
        .unwrap();

        // Active Phone B is deleted from Windows Bluetooth pairings while Phone A remains paired.
        let err = resolve_phone_profile(
            Some(&env.state),
            None,
            &PeerOptions::default(),
            &[peer_a.clone()],
            verify_any,
            |candidates| {
                // Picker only receives paired Phone A, proving Phone B was NOT silently substituted.
                assert_eq!(candidates.len(), 1);
                assert_eq!(candidates[0].address, peer_a.address);
                Err("selection cancelled in test".into())
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("cancelled"));

        // Explicit --phone "Phone B" also fails closed when Phone B is unpaired.
        let explicit_err = resolve_phone_profile(
            Some(&env.state),
            None,
            &PeerOptions {
                select_profile: Some("Phone B".into()),
                ..PeerOptions::default()
            },
            &[peer_a],
            verify_any,
            |_| unreachable!(),
        )
        .unwrap_err();
        assert!(explicit_err.to_string().contains("no longer paired"));
    }

    #[test]
    fn cancelling_choose_phone_preserves_existing_active_profile_and_settings() {
        let env = TempState::new();
        let peers = vec![PairedPeer {
            name: "Primary iPhone".into(),
            address: 0x021122334455,
            phone_class: true,
        }];
        let first = resolve_phone_profile(
            Some(&env.state),
            None,
            &PeerOptions::default(),
            &peers,
            verify_any,
            |_| Ok(0),
        )
        .unwrap();
        let mut custom = first.settings.clone();
        custom.fps = 60;
        settings::save_settings(first.settings_path.as_ref().unwrap(), &custom).unwrap();

        let cancel_err = resolve_phone_profile(
            Some(&env.state),
            None,
            &PeerOptions {
                choose: true,
                ..PeerOptions::default()
            },
            &peers,
            verify_any,
            |_| Err("Phone selection cancelled".into()),
        )
        .unwrap_err();
        assert!(cancel_err.to_string().contains("cancelled"));

        let resumed = resolve_phone_profile(
            Some(&env.state),
            None,
            &PeerOptions::default(),
            &peers,
            verify_any,
            |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(resumed.profile_id, first.profile_id);
        assert_eq!(resumed.settings, custom);
    }

    #[test]
    fn clean_forget_removes_profile_and_preferences_without_activating_another() {
        let env = TempState::new();
        let peers = vec![
            PairedPeer {
                name: "Phone One".into(),
                address: 0x021122334455,
                phone_class: true,
            },
            PairedPeer {
                name: "Phone Two".into(),
                address: 0x02aabbccddee,
                phone_class: true,
            },
        ];
        fs::write(env.state.homekit_db(), b"pairing-db").unwrap();

        let p1 = resolve_phone_profile(
            Some(&env.state),
            None,
            &PeerOptions::default(),
            &peers,
            verify_any,
            |_| Ok(0),
        )
        .unwrap();
        let p2 = resolve_phone_profile(
            Some(&env.state),
            None,
            &PeerOptions {
                choose: true,
                ..PeerOptions::default()
            },
            &peers,
            verify_any,
            |_| Ok(1),
        )
        .unwrap();

        let forgotten = forget_profile_by_name(&env.state, "Phone Two").unwrap();
        assert_eq!(forgotten, "Phone Two");
        assert!(!p2.settings_path.as_ref().unwrap().exists());
        assert!(p1.settings_path.as_ref().unwrap().exists());
        assert!(env.state.homekit_db().exists());
        assert_eq!(env.state.load_selected_peer().unwrap(), None);

        let listed = list_profiles_readonly(&env.state).unwrap();
        assert_eq!(listed, vec![("Phone One".to_owned(), false)]);

        // Because active profile was forgotten, Phone One is NOT auto-activated.
        let err = resolve_phone_profile(
            Some(&env.state),
            None,
            &PeerOptions::default(),
            &peers,
            verify_any,
            |_| Err("must ask explicitly".into()),
        )
        .unwrap_err();
        assert!(err.to_string().contains("must ask explicitly"));

        // Re-activating Phone One explicitly preserves its saved profile, then forget_active cleans it.
        resolve_phone_profile(
            Some(&env.state),
            None,
            &PeerOptions {
                select_profile: Some("Phone One".into()),
                ..PeerOptions::default()
            },
            &peers,
            verify_any,
            |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(
            forget_active_profile(&env.state).unwrap(),
            Some("Phone One".into())
        );
        assert!(!p1.settings_path.as_ref().unwrap().exists());
        assert!(list_profiles_readonly(&env.state).unwrap().is_empty());
        assert!(env.state.homekit_db().exists());
    }

    #[test]
    fn deduplicates_identical_bluetooth_names_and_checks_reconnect_impact() {
        let env = TempState::new();
        let peers = vec![
            PairedPeer {
                name: "iPhone".into(),
                address: 0x021122334455,
                phone_class: true,
            },
            PairedPeer {
                name: "iPhone".into(),
                address: 0x02aabbccddee,
                phone_class: true,
            },
        ];
        let p1 = resolve_phone_profile(
            Some(&env.state),
            None,
            &PeerOptions::default(),
            &peers,
            verify_any,
            |_| Ok(0),
        )
        .unwrap();
        let p2 = resolve_phone_profile(
            Some(&env.state),
            None,
            &PeerOptions {
                choose: true,
                ..PeerOptions::default()
            },
            &peers,
            verify_any,
            |_| Ok(1),
        )
        .unwrap();
        assert_eq!(p1.profile_name, "iPhone");
        assert_eq!(p2.profile_name, "iPhone (2)");

        let mut base = DesktopSettings::default();
        let mut vol_only = base.clone();
        vol_only.volume_percent = 40;
        let impact_vol = switch_impact(0x021122334455, &base, 0x021122334455, &vol_only);
        assert!(!impact_vol.reconnect_required);

        let mut display_changed = base.clone();
        display_changed.fps = 60;
        let impact_disp = switch_impact(0x021122334455, &base, 0x021122334455, &display_changed);
        assert!(impact_disp.display_negotiation_changed && impact_disp.reconnect_required);

        base.microphone_device = Some("Mic A".into());
        let mut mic_changed = base.clone();
        mic_changed.microphone_device = Some("Mic B".into());
        let impact_mic = switch_impact(0x021122334455, &base, 0x021122334455, &mic_changed);
        assert!(impact_mic.audio_input_changed && impact_mic.reconnect_required);

        let impact_peer = switch_impact(0x021122334455, &base, 0x02aabbccddee, &base);
        assert!(impact_peer.peer_changed && impact_peer.reconnect_required);
    }

    #[test]
    fn rejects_invalid_store_fields_ids_and_symlinks() {
        assert!(validate_profile_name("").is_err());
        assert!(validate_profile_name("--flag").is_err());
        assert!(validate_profile_name("bad\nname").is_err());
        assert!(validate_profile_name(&"a".repeat(65)).is_err());
        assert!(validate_profile_id("../escape").is_err());
        assert!(validate_profile_id("p0").is_err());
        assert!(validate_profile_id("p01").is_err());
        assert_eq!(validate_profile_id("p12").unwrap(), 12);

        let bad_secret_json = br#"{"version":1,"next_id":2,"active_profile_id":"p1","profiles":[{"id":"p1","name":"Phone","peer_address":2263487317077}],"wifi_password":"secret"}"#;
        assert!(parse_store(bad_secret_json).is_err());
        let bad_mic_json = br#"{"version":1,"next_id":2,"active_profile_id":"p1","profiles":[{"id":"p1","name":"Phone","peer_address":2263487317077,"microphone_enabled":true}]}"#;
        assert!(parse_store(bad_mic_json).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let env = TempState::new();
            let outside = env.root.join("outside.json");
            fs::write(&outside, "{}").unwrap();
            symlink(&outside, store_path(&env.state)).unwrap();
            assert!(
                load_store_with_migration(&env.state, None, &[]).is_err()
            );
        }
    }
}
