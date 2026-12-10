//! Named paired-phone profiles and per-phone display/audio preferences.
//!
//! `STATE_DIR/phone-profiles.json` is the single source of truth for saved
//! phone identity and the active profile. Each phone's non-secret
//! `DesktopSettings` is stored in `STATE_DIR/phone-profile-<id>.json`.
//! WLAN passphrases and automatic microphone consent are never persisted here.

use std::{
    collections::HashSet,
    error::Error,
    fs,
    io,
    path::{Path, PathBuf},
};

use catplay_carplay_rx_gadget::WirelessIdentityPaths;
use catplay_desktop::settings::{self, DesktopSettings};

pub const STORE_VERSION: u64 = 2;
pub const STORE_FILE_NAME: &str = "phone-profiles.json";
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
    // Stable profile IDs, not mutable display names or discovery order.
    preference_order: Vec<String>,
    auto_connect: bool,
    auto_fallback: bool,
}

impl PhoneProfileStore {
    pub fn empty() -> Self {
        Self {
            version: STORE_VERSION,
            next_id: 1,
            active_profile_id: None,
            profiles: Vec::new(),
            preference_order: Vec::new(),
            auto_connect: false,
            auto_fallback: false,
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
            "version" | "next_id" | "active_profile_id" | "profiles" | "preference_order" | "auto_connect" | "auto_fallback"
        ) {
            return Err(format!("unsupported key in phone profiles store: {key}"));
        }
    }
    let version = obj
        .get("version")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| "missing phone profiles store version".to_owned())?;
    if version != 1 && version != STORE_VERSION {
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
    let (preference_order, auto_connect, auto_fallback) = if version == 1 {
        // Old profiles retain remembered manual startup; new automation is off.
        if ["preference_order", "auto_connect", "auto_fallback"].iter().any(|k| obj.contains_key(*k)) {
            return Err("version 1 must not contain connection preferences".into());
        }
        (Vec::new(), false, false)
    } else {
        let order = obj.get("preference_order").and_then(|v| v.as_array())
            .ok_or("invalid preference_order")?;
        let mut seen = HashSet::new();
        let mut ids = Vec::new();
        for value in order {
            let id = value.as_str().ok_or("invalid preferred profile ID")?;
            if !seen_ids.contains(id) || !seen.insert(id) {
                return Err("unknown or duplicate preferred profile ID".into());
            }
            ids.push(id.to_owned());
        }
        let auto = obj.get("auto_connect").and_then(|v| v.as_bool()).ok_or("invalid auto_connect")?;
        let fallback = obj.get("auto_fallback").and_then(|v| v.as_bool()).ok_or("invalid auto_fallback")?;
        if (auto && ids.is_empty()) || (fallback && !auto) {
            return Err("inconsistent automatic connection preferences".into());
        }
        (ids, auto, fallback)
    };
    Ok(PhoneProfileStore {
        version: STORE_VERSION,
        next_id,
        active_profile_id,
        profiles,
        preference_order,
        auto_connect,
        auto_fallback,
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
        "preference_order": store.preference_order,
        "auto_connect": store.auto_connect,
        "auto_fallback": store.auto_fallback,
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

pub fn load_store(
    state: &WirelessIdentityPaths,
) -> Result<Option<PhoneProfileStore>, Box<dyn Error>> {
    state.ensure_private_dir()?;
    let path = store_path(state);
    match fs::symlink_metadata(&path) {
        Ok(_) => {
            let bytes = read_private_regular_file(&path)?;
            let store = parse_store(&bytes)?;
            Ok(Some(store))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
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

#[cfg(windows)]
pub fn profile_picker_entries(
    state: &WirelessIdentityPaths,
    paired_addresses: &[u64],
) -> Result<Vec<(String, String)>, Box<dyn Error>> {
    if !ensure_existing_private_dir_readonly(state)? { return Ok(Vec::new()); }
    let Some(store) = load_store(state)? else { return Ok(Vec::new()); };
    Ok(store.profiles.iter().map(|profile| {
        let pairing = if paired_addresses.contains(&profile.peer_address) { "paired" } else { "not paired" };
        let remembered = if store.active_profile_id.as_deref() == Some(profile.id.as_str()) { ", remembered" } else { "" };
        let priority = store.preference_order.iter().position(|id| id == &profile.id)
            .map(|n| format!(", priority {}", n + 1)).unwrap_or_default();
        (profile.name.clone(), format!("{} ({pairing}{remembered}{priority})", profile.name))
    }).collect())
}

pub fn list_profiles_readonly(
    state: &WirelessIdentityPaths,
) -> Result<Vec<(String, bool)>, Box<dyn Error>> {
    if !ensure_existing_private_dir_readonly(state)? {
        return Ok(Vec::new());
    }
    let Some(store) = load_store(state)? else {
        return Ok(Vec::new());
    };
    Ok(store
        .profiles
        .iter()
        .map(|p| {
            let active = store.active_profile_id.as_deref() == Some(p.id.as_str());
            (p.name.clone(), active)
        })
        .collect())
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
    let Some(store) = load_store(state)? else {
        return Err(format!("Saved phone profile '{wanted}' not found").into());
    };
    let profile = store
        .profiles
        .iter()
        .find(|p| same_profile_name(&p.name, &wanted))
        .ok_or_else(|| format!("Saved phone profile '{wanted}' not found"))?;
    Ok(profile.peer_address)
}

#[derive(Debug)]
pub enum PinnedPeerError {
    /// Local profile authorization was revoked or could not be established.
    Denied(String),
    /// Windows could not currently establish pairing status.
    Unavailable(String),
}

impl std::fmt::Display for PinnedPeerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Denied(message) | Self::Unavailable(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for PinnedPeerError {}

/// Revalidate a previously resolved identity without selecting, saving or
/// falling back to another profile. Profile IDs and Classic addresses must
/// both match; a re-created profile with the same name is not authorization.
pub fn revalidate_pinned_peer(
    state: Option<&WirelessIdentityPaths>,
    profile: &ResolvedProfile,
    verify: impl FnOnce(u64) -> Result<macaddr::MacAddr6, PinnedPeerError>,
) -> Result<(), PinnedPeerError> {
    let deny = |error: Box<dyn Error>| PinnedPeerError::Denied(error.to_string());
    if let Some(state) = state {
        if !ensure_existing_private_dir_readonly(state).map_err(deny)? {
            return Err(PinnedPeerError::Denied("Saved phone state is missing; select the phone again".into()));
        }
        let store = load_store(state).map_err(deny)?.ok_or_else(||
            PinnedPeerError::Denied("Saved phone store is missing".into()))?;
        if !store.profiles.iter().any(|p|
            p.id == profile.profile_id && p.peer_address == profile.peer_address
        ) {
            return Err(PinnedPeerError::Denied("Saved phone identity changed or was removed; select the phone again".into()));
        }
    }
    if verify(profile.peer_address)? != profile.mac {
        return Err(PinnedPeerError::Denied("Selected phone Classic identity changed".into()));
    }
    Ok(())
}

pub fn forget_active_profile(
    state: &WirelessIdentityPaths,
) -> Result<Option<String>, Box<dyn Error>> {
    state.ensure_private_dir()?;
    let Some(mut store) = load_store(state)? else {
        return Ok(None);
    };
    let Some(active_id) = store.active_profile_id.take() else {
        return Ok(None);
    };
    let Some(idx) = store.profiles.iter().position(|p| p.id == active_id) else {
        save_store(state, &store)?;
        return Ok(None);
    };
    let removed = store.profiles.remove(idx);
    if store.preference_order.first() == Some(&removed.id) && !store.auto_fallback {
        store.auto_connect = false;
    }
    store.preference_order.retain(|id| id != &removed.id);
    if store.preference_order.is_empty() {
        store.auto_connect = false;
        store.auto_fallback = false;
    }
    remove_private_file(&profile_settings_path(state, &removed.id))?;
    save_store(state, &store)?;
    Ok(Some(removed.name))
}

pub fn forget_profile_by_name(
    state: &WirelessIdentityPaths,
    name: &str,
) -> Result<String, Box<dyn Error>> {
    let wanted = validate_profile_name(name)?;
    state.ensure_private_dir()?;
    let Some(mut store) = load_store(state)? else {
        return Err(format!("Saved phone profile '{wanted}' not found").into());
    };
    let idx = store
        .profiles
        .iter()
        .position(|p| same_profile_name(&p.name, &wanted))
        .ok_or_else(|| format!("Saved phone profile '{wanted}' not found"))?;
    let removed = store.profiles.remove(idx);
    if store.preference_order.first() == Some(&removed.id) && !store.auto_fallback {
        store.auto_connect = false;
    }
    store.preference_order.retain(|id| id != &removed.id);
    if store.preference_order.is_empty() {
        store.auto_connect = false;
        store.auto_fallback = false;
    }
    if store.active_profile_id.as_deref() == Some(removed.id.as_str()) {
        store.active_profile_id = None;
    }
    remove_private_file(&profile_settings_path(state, &removed.id))?;
    save_store(state, &store)?;
    Ok(removed.name)
}

/// Configure startup preferences by existing profile names. Persist IDs so a
/// rename cannot change identity. Empty order is valid only with automation off.
pub fn set_connection_preferences(
    state: &WirelessIdentityPaths,
    names: &[String],
    auto_connect: bool,
    auto_fallback: bool,
) -> Result<(), Box<dyn Error>> {
    let mut store = load_store(state)?.unwrap_or_else(PhoneProfileStore::empty);
    if auto_connect && names.is_empty() {
        return Err("Automatic connection requires at least one preferred profile".into());
    }
    if auto_fallback && !auto_connect {
        return Err("Automatic fallback requires automatic connection".into());
    }
    let mut order = Vec::new();
    for name in names {
        let name = validate_profile_name(name)?;
        let profile = store.profiles.iter().find(|p| same_profile_name(&p.name, &name))
            .ok_or_else(|| format!("Unknown phone profile '{name}'"))?;
        if order.contains(&profile.id) {
            return Err(format!("Duplicate preferred profile '{name}'").into());
        }
        order.push(profile.id.clone());
    }
    store.preference_order = order;
    store.auto_connect = auto_connect;
    store.auto_fallback = auto_fallback;
    save_store(state, &store)
}

/// Snapshot only explicitly opted-in automatic fallback candidates. A manual
/// profile, picker, forget or all-paired launch must never create a plan.
pub fn automatic_fallback_order(
    state: &WirelessIdentityPaths,
    options: &crate::lan::PeerOptions,
) -> Result<Vec<crate::fallback::Candidate>, Box<dyn Error>> {
    if options.choose || options.forget || options.all_paired || options.select_profile.is_some()
        || options.profile_name.is_some() {
        return Ok(Vec::new());
    }
    if !ensure_existing_private_dir_readonly(state)? { return Ok(Vec::new()); }
    let Some(store) = load_store(state)? else { return Ok(Vec::new()); };
    if !store.auto_connect || !store.auto_fallback { return Ok(Vec::new()); }
    Ok(preferred_profiles(&store).map(|p| crate::fallback::Candidate {
        id: p.id.clone(), name: p.name.clone(), address: p.peer_address,
    }).collect())
}

/// Ordered startup candidates only. Pairing must be freshly verified separately.
/// Fallback never broadens the set beyond explicitly configured saved profiles.
fn preferred_profiles(store: &PhoneProfileStore) -> impl Iterator<Item = &PhoneProfile> {
    let count = if !store.auto_connect { 0 } else if store.auto_fallback {
        store.preference_order.len()
    } else { 1 };
    store.preference_order.iter().take(count)
        .filter_map(|id| store.profiles.iter().find(|p| &p.id == id))
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn resolve_phone_profile<V, P>(
    state: Option<&WirelessIdentityPaths>,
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
            println!("No saved phone profile to forget; pairing identity unchanged");
        }
    }

    if let Some(ref target_name) = options.select_profile {
        let state = state.ok_or("--phone requires --state-dir")?;
        let wanted = validate_profile_name(target_name)?;
        let mut store = load_store(state)?.ok_or_else(|| format!("Saved phone profile '{wanted}' not found"))?;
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
        let settings_path = profile_settings_path(state, &profile_id);
        let settings = load_profile_settings(&settings_path)?;
        store.active_profile_id = Some(profile_id.clone());
        save_store(state, &store)?;
        println!("Using phone profile: {profile_name}");
        return Ok(ResolvedProfile {
            profile_id,
            profile_name,
            peer_address,
            mac,
            settings_path: Some(settings_path),
            settings,
        });
    }

    let mut loaded_store: Option<PhoneProfileStore> = None;

    if !options.choose && !options.forget {
        if let Some(state) = state {
            if let Some(store) = load_store(state)? {
                if store.auto_connect {
                    // Do not fall through to the remembered peer or discovery
                    // picker when automatic policy cannot select a verified peer.
                    // The operator can explicitly choose or pass --phone.
                    for profile in preferred_profiles(&store) {
                        let Some(peer) = paired_devices.iter().find(|p| p.address == profile.peer_address) else { continue };
                        let Ok(mac) = verify_fn(peer) else { continue };
                        let settings_path = profile_settings_path(state, &profile.id);
                        let settings = load_profile_settings(&settings_path)?;
                        return Ok(ResolvedProfile {
                            profile_id: profile.id.clone(),
                            profile_name: profile.name.clone(),
                            peer_address: profile.peer_address,
                            mac,
                            settings_path: Some(settings_path),
                            settings,
                        });
                    }
                    return Err("No verified preferred phone; choose a phone explicitly".into());
                }
                if let Some(active_id) = store.active_profile_id.clone() {
                    if let Some(idx) = store.profiles.iter().position(|p| p.id == active_id) {
                        let peer_addr = store.profiles[idx].peer_address;
                        let verified = paired_devices
                            .iter()
                            .find(|p| p.address == peer_addr)
                            .and_then(|peer| verify_fn(peer).ok().map(|mac| (peer, mac)));
                        if let Some((_peer, mac)) = verified {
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
            // No store: stay empty and require explicit selection/picker below.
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
            None => load_store(state)?.unwrap_or_else(PhoneProfileStore::empty),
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
            }
            let profile = store.profiles[idx].clone();
            store.active_profile_id = Some(profile.id.clone());
            let settings_path = profile_settings_path(state, &profile.id);
            let settings = load_profile_settings(&settings_path)?;
            save_store(state, &store)?;
            println!("Selected phone profile saved: {}", profile.name);
            return Ok(ResolvedProfile {
                profile_id: profile.id,
                profile_name: profile.name,
                peer_address: peer.address,
                mac,
                settings_path: Some(settings_path),
                settings,
            });
        }

        let profile_name = if let Some(ref explicit_name) = options.profile_name {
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
            unique_profile_name(&sanitize_bluetooth_name(&peer.name), &store.profiles, None)
        };
        let profile_id = next_profile_id(&mut store)?;
        let settings_path = profile_settings_path(state, &profile_id);
        let settings = DesktopSettings::default();
        // Strict per-phone isolation: new profiles always start from default
        // display/audio preferences rather than copying another phone's settings.
        settings::save_settings(&settings_path, &settings)?;
        let profile = PhoneProfile {
            id: profile_id.clone(),
            name: profile_name.clone(),
            peer_address: peer.address,
        };
        store.profiles.push(profile);
        store.active_profile_id = Some(profile_id.clone());
        save_store(state, &store)?;
        println!("Selected phone profile saved: {profile_name}");
        return Ok(ResolvedProfile {
            profile_id,
            profile_name,
            peer_address: peer.address,
            mac,
            settings_path: Some(settings_path),
            settings,
        });
    }

    let settings = DesktopSettings::default();
    Ok(ResolvedProfile {
        profile_id: String::new(),
        profile_name: sanitize_bluetooth_name(&peer.name),
        peer_address: peer.address,
        mac,
        settings_path: None,
        settings,
    })
}


fn next_profile_id(store: &mut PhoneProfileStore) -> Result<String, Box<dyn Error>> {
    if store.profiles.len() >= MAX_PROFILES {
        return Err("Maximum number of saved phone profiles reached; forget an unused profile first".into());
    }
    let id = format!("p{}", store.next_id);
    store.next_id = store
        .next_id
        .checked_add(1)
        .ok_or("Phone profile ID counter overflow")?;
    Ok(id)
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
        peer_changed || display_negotiation_changed || audio_input_changed || audio_output_changed;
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
    use catplay_desktop::settings::{AudioBackend, PanelMode, SETTINGS_FILE_NAME};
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
    fn ordered_startup_selection_is_opt_in_and_manual_wins() {
        let env = TempState::new();
        let peers = [
            PairedPeer { name: "Alpha".into(), address: 0x021122334455, phone_class: true },
            PairedPeer { name: "Beta".into(), address: 0x02aabbccddee, phone_class: true },
            PairedPeer { name: "Other".into(), address: 0x020000000003, phone_class: true },
        ];
        let choose = PeerOptions { choose: true, ..Default::default() };
        for index in [0, 1] {
            resolve_phone_profile(Some(&env.state), &choose, &peers, verify_any, |_| Ok(index)).unwrap();
        }
        let normal = PeerOptions::default();
        let select = |options: &PeerOptions, available: &[PairedPeer]| {
            resolve_phone_profile(Some(&env.state), options, available, verify_any,
                |_| panic!("automatic policy must not invoke the picker"))
        };
        assert_eq!(select(&normal, &peers).unwrap().profile_name, "Beta");
        let names = ["Alpha".to_owned(), "Beta".to_owned()];
        set_connection_preferences(&env.state, &names, true, false).unwrap();
        assert_eq!(select(&normal, &peers).unwrap().profile_name, "Alpha");
        assert!(select(&normal, &peers[1..]).is_err());
        let manual = PeerOptions { select_profile: Some("Beta".into()), ..Default::default() };
        assert_eq!(select(&manual, &peers).unwrap().profile_name, "Beta");
        assert_eq!(select(&normal, &peers).unwrap().profile_name, "Alpha");
        set_connection_preferences(&env.state, &names, true, true).unwrap();
        assert_eq!(select(&normal, &peers[1..]).unwrap().profile_name, "Beta");
        assert!(select(&normal, &peers[2..]).is_err());
        let result = resolve_phone_profile(Some(&env.state), &normal, &peers,
            |peer| if peer.name == "Alpha" { Err("pairing changed".into()) } else { verify_any(peer) },
            |_| panic!("must not invite unknown peer")).unwrap();
        assert_eq!(result.profile_name, "Beta");
        assert!(set_connection_preferences(&env.state, &["Alpha".into(), "alpha".into()], true, true).is_err());
        assert!(set_connection_preferences(&env.state, &["Other".into()], true, false).is_err());
        assert!(set_connection_preferences(&env.state, &[], true, false).is_err());
        assert!(set_connection_preferences(&env.state, &names, false, true).is_err());
        assert_eq!(select(&normal, &peers).unwrap().profile_name, "Alpha");
        forget_profile_by_name(&env.state, "Alpha").unwrap();
        assert_eq!(select(&normal, &peers).unwrap().profile_name, "Beta");
        forget_profile_by_name(&env.state, "Beta").unwrap();
        let store = load_store(&env.state).unwrap().unwrap();
        assert!(!store.auto_connect && !store.auto_fallback && store.preference_order.is_empty());
    }

    #[test]
    fn reconnect_revalidates_exact_profile_without_fallback() {
        let env = TempState::new();
        let peers = [
            PairedPeer { name: "Alpha".into(), address: 0x021122334455, phone_class: true },
            PairedPeer { name: "Beta".into(), address: 0x02aabbccddee, phone_class: true },
        ];
        let choose = PeerOptions { choose: true, ..Default::default() };
        let alpha = resolve_phone_profile(Some(&env.state), &choose, &peers, verify_any, |_| Ok(0)).unwrap();
        let beta = resolve_phone_profile(Some(&env.state), &choose, &peers, verify_any, |_| Ok(1)).unwrap();
        let verify = |raw| mac_from_raw(raw).map_err(PinnedPeerError::Denied);
        set_connection_preferences(&env.state, &["Beta".into(), "Alpha".into()], true, true).unwrap();
        revalidate_pinned_peer(Some(&env.state), &alpha, verify).unwrap();
        assert!(matches!(revalidate_pinned_peer(Some(&env.state), &alpha, |_| Ok(beta.mac)), Err(PinnedPeerError::Denied(_))));
        assert!(matches!(revalidate_pinned_peer(Some(&env.state), &alpha, |_| Err(PinnedPeerError::Unavailable("radio unavailable".into()))), Err(PinnedPeerError::Unavailable(_))));
        forget_profile_by_name(&env.state, "Alpha").unwrap();
        assert!(revalidate_pinned_peer(Some(&env.state), &alpha, |_| panic!("deleted identity must not be queried")).is_err());
        let replacement = resolve_phone_profile(Some(&env.state), &choose, &peers, verify_any, |_| Ok(0)).unwrap();
        assert_ne!(alpha.profile_id, replacement.profile_id);
        assert!(revalidate_pinned_peer(Some(&env.state), &alpha, verify).is_err());
        revalidate_pinned_peer(Some(&env.state), &replacement, verify).unwrap();
        revalidate_pinned_peer(None, &alpha, verify).unwrap();
    }

    #[test]
    fn legacy_store_migrates_without_enabling_automation() {
        let raw = br#"{"version":1,"next_id":2,"active_profile_id":"p1","profiles":[{"id":"p1","name":"Phone","peer_address":2263487317077}]}"#;
        let store = parse_store(raw).unwrap();
        assert_eq!(store.version, STORE_VERSION);
        assert_eq!(store.active_profile_id.as_deref(), Some("p1"));
        assert!(!store.auto_connect && !store.auto_fallback);
        assert!(store.preference_order.is_empty());
        assert_eq!(parse_store(&store_to_bytes(&store).unwrap()).unwrap(), store);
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
        a_settings.panel_mode = PanelMode::Right;
        a_settings.panel_size_percent = 40;
        a_settings.audio_backend = AudioBackend::SystemDefault;
        a_settings.audio_device = Some("Studio Monitors".into());
        a_settings.microphone_device = Some("Headset Mic".into());
        settings::save_settings(phone_a.settings_path.as_ref().unwrap(), &a_settings).unwrap();

        // Pick phone B with explicit --choose-phone and custom --profile-name.
        let phone_b = resolve_phone_profile(
            Some(&env.state),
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
        b_settings.panel_mode = PanelMode::Bottom;
        b_settings.panel_size_percent = 25;
        settings::save_settings(phone_b.settings_path.as_ref().unwrap(), &b_settings).unwrap();

        // Switch back to Phone A by name: verifies isolation both ways.
        let back_to_a = resolve_phone_profile(
            Some(&env.state),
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
            &PeerOptions::default(),
            &[peer_a.clone(), peer_b.clone()],
            verify_any,
            |_| Ok(0),
        )
        .unwrap();
        resolve_phone_profile(
            Some(&env.state),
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
            &PeerOptions::default(),
            &peers,
            verify_any,
            |_| Ok(0),
        )
        .unwrap();
        let p2 = resolve_phone_profile(
            Some(&env.state),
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

        let listed = list_profiles_readonly(&env.state).unwrap();
        assert_eq!(listed, vec![("Phone One".to_owned(), false)]);

        // Because active profile was forgotten, Phone One is NOT auto-activated.
        let err = resolve_phone_profile(
            Some(&env.state),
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
            &PeerOptions::default(),
            &peers,
            verify_any,
            |_| Ok(0),
        )
        .unwrap();
        let p2 = resolve_phone_profile(
            Some(&env.state),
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
                load_store(&env.state).is_err()
            );
        }
    }
}
