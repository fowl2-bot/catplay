//! Preferred iPhone order, kept as one Bluetooth MAC per line (adapted from
//! upstream catplay PR #88). Blank lines and `#` comments are ignored.
//!
//! The list is a paging and invitation preference. It is not an allow list and
//! grants no admission.

use std::{
    io,
    path::{Path, PathBuf},
};

use macaddr::MacAddr6;

use crate::persist_file;

pub const PHONE_PRIORITY_FILE: &str = "/persist/phone_priority.txt";
pub const MAX_PRIORITY_PHONES: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PhonePriorityError {
    #[error("not a Bluetooth address (expected XX:XX:XX:XX:XX:XX): {0:?}")]
    InvalidAddress(String),
    #[error("duplicate address: {0}")]
    Duplicate(MacAddr6),
    #[error("more than {MAX_PRIORITY_PHONES} phones")]
    TooMany,
}

/// Strict `XX:XX:XX:XX:XX:XX` (either case). All-zero and broadcast are rejected.
pub fn parse_bluetooth_address(text: &str) -> Result<MacAddr6, PhonePriorityError> {
    let invalid = || PhonePriorityError::InvalidAddress(text.chars().take(32).collect());
    let strict = text.len() == 17
        && text
            .bytes()
            .enumerate()
            .all(|(i, b)| if i % 3 == 2 { b == b':' } else { b.is_ascii_hexdigit() });
    if !strict {
        return Err(invalid());
    }
    let mac: MacAddr6 = text.parse().map_err(|_| invalid())?;
    if mac.is_nil() || mac.is_broadcast() {
        return Err(invalid());
    }
    Ok(mac)
}

/// Validates a user-supplied list; any bad entry rejects the whole list.
pub fn validate_priority_list<S: AsRef<str>>(entries: &[S]) -> Result<Vec<MacAddr6>, PhonePriorityError> {
    if entries.len() > MAX_PRIORITY_PHONES {
        return Err(PhonePriorityError::TooMany);
    }
    let mut phones = Vec::with_capacity(entries.len());
    for entry in entries {
        let mac = parse_bluetooth_address(entry.as_ref())?;
        if phones.contains(&mac) {
            return Err(PhonePriorityError::Duplicate(mac));
        }
        phones.push(mac);
    }
    Ok(phones)
}

fn line_address(line: &str) -> Option<MacAddr6> {
    parse_bluetooth_address(line.split('#').next().unwrap_or("").trim()).ok()
}

/// Lenient file parser: skips invalid lines and duplicates.
pub fn parse_phone_priority(text: &str) -> Vec<MacAddr6> {
    let mut phones = Vec::new();
    for mac in text.lines().filter_map(line_address) {
        if phones.len() < MAX_PRIORITY_PHONES && !phones.contains(&mac) {
            phones.push(mac);
        }
    }
    phones
}

/// Priority entries followed by any additional fallback phones, without duplicates.
pub fn ordered_candidates(priority: &[MacAddr6], fallbacks: impl IntoIterator<Item = Option<MacAddr6>>) -> Vec<MacAddr6> {
    let mut candidates = priority.to_vec();
    for mac in fallbacks.into_iter().flatten() {
        if !candidates.contains(&mac) {
            candidates.push(mac);
        }
    }
    candidates
}

/// File-backed preferred order. Every change is an atomic replace that refuses
/// symlinks, so a damaged file is reported instead of overwritten.
#[derive(Debug, Clone)]
pub struct PhonePriorityStore {
    path: PathBuf,
}

impl Default for PhonePriorityStore {
    fn default() -> Self {
        Self::new(PHONE_PRIORITY_FILE)
    }
}

impl PhonePriorityStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A missing file is an empty list.
    pub fn load(&self) -> io::Result<Vec<MacAddr6>> {
        Ok(parse_phone_priority(&persist_file::read(&self.path)?.unwrap_or_default()))
    }

    /// Replaces the whole list (comments are not kept).
    pub fn set<S: AsRef<str>>(&self, entries: &[S]) -> io::Result<()> {
        let phones = validate_priority_list(entries).map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
        let _lock = persist_file::lock(&self.path)?;
        let content: String = phones.iter().map(|mac| format!("{mac}\n")).collect();
        persist_file::write_atomic(&self.path, &content)
    }

    /// Appends a first-seen phone at the lowest priority. Returns `false` when it
    /// is already listed or the list is full.
    pub fn record(&self, mac: MacAddr6) -> io::Result<bool> {
        // Skip the lock (and its file) when there is nothing to change.
        if self.load()?.contains(&mac) {
            return Ok(false);
        }
        let _lock = persist_file::lock(&self.path)?;
        let mut text = persist_file::read(&self.path)?.unwrap_or_default();
        let phones = parse_phone_priority(&text);
        if phones.contains(&mac) || phones.len() >= MAX_PRIORITY_PHONES {
            return Ok(false);
        }
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&format!("{mac}\n"));
        persist_file::write_atomic(&self.path, &text)?;
        Ok(true)
    }

    /// Removes every line naming this phone, keeping the rest of the file.
    pub fn forget(&self, mac: MacAddr6) -> io::Result<bool> {
        let _lock = persist_file::lock(&self.path)?;
        let Some(text) = persist_file::read(&self.path)? else {
            return Ok(false);
        };
        if !text.lines().any(|line| line_address(line) == Some(mac)) {
            return Ok(false);
        }
        let kept: String = text
            .split_inclusive('\n')
            .filter(|line| line_address(line) != Some(mac))
            .collect();
        persist_file::write_atomic(&self.path, &kept)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mac(last: u8) -> MacAddr6 {
        MacAddr6::new(0x02, 0x11, 0x22, 0x33, 0x44, last)
    }

    #[test]
    fn parses_comments_blanks_duplicates_and_invalid_lines() {
        let text = "# preferred order\r\n\
                    02:11:22:33:44:01\r\n\
                    \n\
                    02:11:22:33:44:02 # second\n\
                    02:11:22:33:44:01\n\
                    02-11-22-33-44-03\n\
                    invalid\n";
        assert_eq!(parse_phone_priority(text), vec![mac(1), mac(2)]);
        assert!(parse_phone_priority("").is_empty());
    }

    #[test]
    fn strict_validation_rejects_bad_lists() {
        for bad in ["", "021122334401", "02-11-22-33-44-01", "00:00:00:00:00:00", "FF:FF:FF:FF:FF:FF", "../etc/passwd", "02:11:22:33:44:01\n"] {
            assert!(parse_bluetooth_address(bad).is_err(), "{bad:?}");
        }
        assert_eq!(validate_priority_list(&["02:11:22:33:44:01"]), Ok(vec![mac(1)]));
        assert_eq!(
            validate_priority_list(&["02:11:22:33:44:0a", "02:11:22:33:44:0A"]),
            Err(PhonePriorityError::Duplicate(mac(10)))
        );
        let many: Vec<String> = (0..=MAX_PRIORITY_PHONES as u8).map(|i| mac(i).to_string()).collect();
        assert_eq!(validate_priority_list(&many), Err(PhonePriorityError::TooMany));
        assert_eq!(parse_phone_priority(&many.join("\n")).len(), MAX_PRIORITY_PHONES);
    }

    #[test]
    fn ordered_candidates_preserve_priority_and_deduplicate_fallbacks() {
        assert_eq!(ordered_candidates(&[mac(1), mac(2)], [Some(mac(2)), None, Some(mac(3))]), vec![mac(1), mac(2), mac(3)]);
        assert_eq!(ordered_candidates(&[], [None, Some(mac(3))]), vec![mac(3)]);
    }

    #[test]
    fn records_first_seen_and_forgets_without_losing_comments() {
        let dir = persist_file::test_dir("priority");
        let store = PhonePriorityStore::new(dir.join("phone_priority.txt"));
        assert!(store.load().unwrap().is_empty());
        assert!(!store.forget(mac(1)).unwrap());
        std::fs::write(store.path(), "# driver\n02:11:22:33:44:01").unwrap();
        assert!(store.record(mac(2)).unwrap());
        assert!(!store.record(mac(2)).unwrap());
        assert_eq!(store.load().unwrap(), vec![mac(1), mac(2)]);
        assert!(store.forget(mac(1)).unwrap());
        assert!(!store.forget(mac(1)).unwrap());
        assert_eq!(std::fs::read_to_string(store.path()).unwrap(), "# driver\n02:11:22:33:44:02\n");
        store.set(&["02:11:22:33:44:03", "02:11:22:33:44:02"]).unwrap();
        assert_eq!(store.load().unwrap(), vec![mac(3), mac(2)]);
        assert!(store.set(&["bad"]).is_err());
        assert_eq!(store.load().unwrap(), vec![mac(3), mac(2)]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinks_traversal_and_oversized_files() {
        let dir = persist_file::test_dir("priority-unsafe");
        let victim = dir.join("victim");
        std::fs::write(&victim, "keep\n").unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        let store = PhonePriorityStore::new(&link);
        assert!(store.load().is_err());
        assert!(store.record(mac(1)).is_err());
        assert!(store.set(&["02:11:22:33:44:01"]).is_err());
        assert!(store.forget(mac(1)).is_err());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep\n");

        assert!(PhonePriorityStore::new(dir.join("../x")).load().is_err());
        assert!(PhonePriorityStore::new("relative").load().is_err());

        let big = PhonePriorityStore::new(dir.join("big"));
        std::fs::write(big.path(), "#".repeat(9000)).unwrap();
        assert!(big.record(mac(1)).is_err());
        assert_eq!(std::fs::metadata(big.path()).unwrap().len(), 9000);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
