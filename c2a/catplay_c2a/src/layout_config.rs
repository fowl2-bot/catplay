//! Saves the layout designer's Apply to the `[split_screen]` table of the
//! config file the process loaded.
//!
//! Only `split_mode` and `split_strip` are edited, plus `split_widgets` when the
//! file's value could not reproduce the applied layout. Every other byte is
//! kept. The file is replaced by an atomic rename, so a crash or a full disk
//! leaves either the old or the new document.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    ops::Range,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock, PoisonError},
};

use catplay_fb::split_screen::{LayoutMode, SplitConfig, SplitLayout, SplitMode};
use log::warn;
use toml::de::{DeTable, DeValue};

use crate::split_screen::config_from;

const TABLE: &str = "split_screen";
const MODE: &str = "split_mode";
const WIDGETS: &str = "split_widgets";
const STRIP: &str = "split_strip";

static SOURCE: OnceLock<PathBuf> = OnceLock::new();

/// Remember which file the configuration was loaded from.
pub fn set_source(path: &Path) {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    let _ = SOURCE.set(path);
}

pub fn source() -> Option<&'static Path> {
    SOURCE.get().map(PathBuf::as_path)
}

#[derive(Debug, thiserror::Error)]
pub enum SaveError {
    #[error("config file not found")]
    Missing,
    #[error("config file is read-only")]
    ReadOnly,
    #[error("layout does not fit the display")]
    InvalidLayout,
    #[error("config file cannot be edited safely")]
    Unsupported,
    #[error("config write failed: {0}")]
    Io(io::Error),
}

impl SaveError {
    /// Short text for the dashboard.
    pub fn status(&self) -> &'static str {
        match self {
            Self::Missing => "Not saved: no config",
            Self::ReadOnly => "Not saved: read-only",
            Self::InvalidLayout => "Not saved: bad layout",
            Self::Unsupported => "Not saved: edit by hand",
            Self::Io(_) => "Not saved: write failed",
        }
    }
}

impl From<io::Error> for SaveError {
    fn from(err: io::Error) -> Self {
        match err.kind() {
            io::ErrorKind::NotFound => Self::Missing,
            io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => Self::ReadOnly,
            _ => Self::Io(err),
        }
    }
}

/// The layout currently in the file. `None` if it cannot be read or parsed.
pub fn load(path: &Path) -> Option<SplitConfig> {
    let table: toml::Table = toml::from_str(&fs::read_to_string(path).ok()?).ok()?;
    Some(config_from(table.get(TABLE)))
}

/// Save `config`, validated against a `width` x `height` display. Does not
/// write when the file already describes it.
pub fn save(path: &Path, config: SplitConfig, (width, height): (u32, u32)) -> Result<(), SaveError> {
    let fits = config.mode == SplitMode::Off || SplitLayout::compute(&config, width, height).mode() != LayoutMode::Fullscreen;
    let even = config
        .strip
        .is_none_or(|n| n & 1 == 0 && config.mode != SplitMode::Off);
    if !fits || !even {
        return Err(SaveError::InvalidLayout);
    }
    static WRITER: Mutex<()> = Mutex::new(());
    let _writer = WRITER.lock().unwrap_or_else(PoisonError::into_inner);

    // Replace the file behind a symlink, not the link.
    let path = fs::canonicalize(path)?;
    let metadata = fs::metadata(&path)?;
    if !metadata.is_file() {
        return Err(SaveError::Unsupported);
    }
    // A rename would silently replace a write-protected file.
    if metadata.permissions().readonly() {
        return Err(SaveError::ReadOnly);
    }
    let old = fs::read_to_string(&path).map_err(|err| match err.kind() {
        io::ErrorKind::InvalidData => SaveError::Unsupported,
        _ => err.into(),
    })?;
    match edit(&old, config)? {
        Some(new) => Ok(replace(&path, &metadata, |file| file.write_all(new.as_bytes()))?),
        None => Ok(()),
    }
}

/// Write a sibling temporary file, sync it and rename it over `path`.
fn replace(path: &Path, original: &fs::Metadata, fill: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let mut temp_name = std::ffi::OsString::from(".");
    temp_name.push(name);
    temp_name.push(".layout.tmp");
    let temp = dir.join(temp_name);
    // Left over only if an earlier save was interrupted.
    match fs::remove_file(&temp) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
        _ => {}
    }
    // The config holds the Wi-Fi password: never wider than the original.
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let result = (|| {
        let created = file.metadata()?;
        if (created.uid(), created.gid()) != (original.uid(), original.gid()) {
            std::os::unix::fs::fchown(&file, Some(original.uid()), Some(original.gid()))?;
        }
        file.set_permissions(original.permissions())?;
        fill(&mut file)?;
        file.sync_all()?;
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
        return result;
    }
    // The new document is already in place, so this is not a failed save.
    if let Err(err) = File::open(dir).and_then(|dir| dir.sync_all()) {
        warn!("Layout saved, but the config directory could not be synced: {err}");
    }
    Ok(())
}

/// The edited document, or `None` if `old` already describes `config`.
fn edit(old: &str, config: SplitConfig) -> Result<Option<String>, SaveError> {
    let before: toml::Table = toml::from_str(old).map_err(|_| SaveError::Unsupported)?;
    if config_from(before.get(TABLE)) == config {
        return Ok(None);
    }
    let document = DeTable::parse(old).map_err(|_| SaveError::Unsupported)?;
    let section = match document.get_ref().get(TABLE) {
        Some(value) => match value.get_ref() {
            DeValue::Table(table) => Some((value.span(), table)),
            _ => return Err(SaveError::Unsupported),
        },
        None => None,
    };

    let mut values = vec![(MODE, Some(format!("\"{}\"", config.mode.as_str())))];
    // Keep the user's widget list unless it cannot produce this layout.
    let widgets_kept = before
        .get(TABLE)
        .and_then(|table| table.get(WIDGETS))
        .and_then(toml::Value::as_str)
        .and_then(|list| SplitConfig::try_parse("off", list).ok())
        .is_some_and(|parsed| parsed.widgets == config.widgets);
    if !widgets_kept {
        values.push((WIDGETS, Some(format!("\"{}\"", config.widgets))));
    }
    values.push((STRIP, config.strip.map(|n| n.to_string())));

    let newline = if old.contains("\r\n") { "\r\n" } else { "\n" };
    let mut edits: Vec<(Range<usize>, String)> = Vec::new();
    let mut added = String::new();
    for (name, value) in values {
        let entry = section
            .as_ref()
            .and_then(|(_, table)| table.get_key_value(name));
        match (entry, value) {
            (Some((_, current)), Some(value)) => edits.push((current.span(), value)),
            (Some((key, current)), None) => {
                edits.push((removal(old, key.span(), current.span())?, String::new()));
            }
            (None, Some(value)) => added.push_str(&format!("{name} = {value}{newline}")),
            (None, None) => {}
        }
    }
    if !added.is_empty() {
        match &section {
            // Directly below the `[split_screen]` header.
            Some((header, _)) if old[header.clone()].starts_with('[') => {
                let at = match old[header.end..].find('\n') {
                    Some(i) => header.end + i + 1,
                    None => {
                        added.insert_str(0, newline);
                        old.len()
                    }
                };
                edits.push((at..at, added));
            }
            Some(_) => return Err(SaveError::Unsupported),
            None => {
                let mut table = String::new();
                if !old.is_empty() {
                    if !old.ends_with('\n') {
                        table.push_str(newline);
                    }
                    table.push_str(newline);
                }
                table.push_str(&format!("[{TABLE}]{newline}{added}"));
                edits.push((old.len()..old.len(), table));
            }
        }
    }

    // Back to front keeps earlier offsets valid.
    edits.sort_by_key(|(range, _)| std::cmp::Reverse((range.start, range.end)));
    let mut new = old.to_owned();
    for (range, text) in edits {
        new.replace_range(range, &text);
    }

    // Never write a document that reads differently from what was intended.
    let after: toml::Table = toml::from_str(&new).map_err(|_| SaveError::Unsupported)?;
    if config_from(after.get(TABLE)) != config || unrelated(before) != unrelated(after) {
        return Err(SaveError::Unsupported);
    }
    Ok(Some(new))
}

/// The bytes to delete to drop one `key = value` line, keeping its comment.
fn removal(text: &str, key: Range<usize>, value: Range<usize>) -> Result<Range<usize>, SaveError> {
    let start = text[..key.start].rfind('\n').map_or(0, |i| i + 1);
    let end = text[value.end..]
        .find('\n')
        .map_or(text.len(), |i| value.end + i + 1);
    let prefix = text[start..key.start].trim_start();
    let rest = text[value.end..end].trim_start();
    if !(prefix.is_empty() || prefix.trim_end() == "split_screen.") {
        return Err(SaveError::Unsupported);
    }
    if rest.is_empty() {
        Ok(start..end)
    } else if rest.starts_with('#') {
        let indent = text[start..key.start].len() - prefix.len();
        let comment = value.end + text[value.end..end].len() - rest.len();
        Ok(start + indent..comment)
    } else {
        Err(SaveError::Unsupported)
    }
}

/// Everything the designer does not own.
fn unrelated(mut document: toml::Table) -> toml::Table {
    let mut section = match document.remove(TABLE) {
        Some(toml::Value::Table(table)) => table,
        _ => toml::Table::new(),
    };
    for key in [MODE, WIDGETS, STRIP] {
        section.remove(key);
    }
    document.insert(TABLE.into(), section.into());
    document
}

#[cfg(test)]
#[path = "layout_config_tests.rs"]
mod layout_designer_config_tests;
