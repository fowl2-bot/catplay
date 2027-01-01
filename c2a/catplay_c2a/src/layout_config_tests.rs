use std::{
    fs,
    io::{self, Write},
    os::unix::fs::{PermissionsExt, symlink},
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

use super::*;

const DISPLAY: (u32, u32) = (800, 480);

struct Dir(PathBuf);
impl Dir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("catplay-layout-config-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn config(&self, body: &str) -> PathBuf {
        let path = self.0.join("catplay.conf");
        fs::write(&path, body).unwrap();
        path
    }
    fn names(&self) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(&self.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn layout(mode: &str, strip: Option<u32>) -> SplitConfig {
    SplitConfig {
        strip,
        ..SplitConfig::parse(mode, "clock,audio")
    }
}

const FULL: &str = r#"# CatPlay config
debug = true   # keep
persist_dir = "/persist/"

[wifi_network]
ssid = "x [split_screen] y"
password = """
[split_screen]
split_mode = "bottom"
"""

[split_screen] # designer
  split_mode   =   'side'   # which side
split_widgets = "clock,audio"
  split_strip = 200 # pixels
custom = [1, 2]

[gadget]
enabled = false
"#;

#[test]
fn only_the_edited_values_change_and_reload() {
    let dir = Dir::new();
    let path = dir.config(FULL);

    let bottom = layout("bottom", Some(112));
    save(&path, bottom, DISPLAY).unwrap();
    let expected = FULL
        .replace("=   'side'   # which side", "=   \"bottom\"   # which side")
        .replace("split_strip = 200 # pixels", "split_strip = 112 # pixels");
    assert_eq!(fs::read_to_string(&path).unwrap(), expected);
    assert_eq!(load(&path), Some(bottom));

    // Default thickness drops the key but keeps its comment.
    let left = layout("left", None);
    save(&path, left, DISPLAY).unwrap();
    let expected = expected
        .replace("\"bottom\"   #", "\"left\"   #")
        .replace("  split_strip = 112 # pixels", "  # pixels");
    assert_eq!(fs::read_to_string(&path).unwrap(), expected);
    assert_eq!(load(&path), Some(left));

    // A missing key goes directly below the header.
    let side = layout("side", Some(216));
    save(&path, side, DISPLAY).unwrap();
    let expected = expected
        .replace("# designer\n", "# designer\nsplit_strip = 216\n")
        .replace("\"left\"   #", "\"side\"   #");
    assert_eq!(fs::read_to_string(&path).unwrap(), expected);
    assert_eq!(load(&path), Some(side));
    assert_eq!(dir.names(), ["catplay.conf"]);
}

#[test]
fn a_missing_section_is_appended_and_reloads_with_widgets() {
    for (before, newline) in [("a = 1", "\n"), ("a = 1\n", "\n"), ("a = 1\r\n", "\r\n")] {
        let dir = Dir::new();
        let path = dir.config(before);
        let side = layout("side", None);
        save(&path, side, DISPLAY).unwrap();
        let lines = [
            "a = 1",
            "",
            "[split_screen]",
            "split_mode = \"side\"",
            "split_widgets = \"clock,audio\"",
        ];
        assert_eq!(fs::read_to_string(&path).unwrap(), lines.join(newline) + newline);
        assert_eq!(load(&path), Some(side));
    }
}

#[test]
fn other_spellings_are_edited_in_place_or_refused() {
    let dir = Dir::new();
    for body in [
        "split_screen = { split_mode = 'side', split_widgets = 'clock,audio' }\n",
        "split_screen.split_mode = 'side'\nsplit_screen.split_widgets = 'clock,audio'\n",
        "[split_screen]\nsplit_mode = 1\nsplit_widgets = 'nonsense'",
        "[split_screen]",
    ] {
        let path = dir.config(body);
        let left = layout("left", None);
        save(&path, left, DISPLAY).unwrap();
        assert_eq!(load(&path), Some(left), "{body}");
    }
    for body in [
        "split_screen = 1\n",
        "split_screen = { split_mode = 'off' }\n",
        "split_screen = { split_mode = 'side', split_widgets = 'clock,audio', split_strip = 200 }\n",
        "[split_screen.extra]\na = 1\n",
        "not toml [",
    ] {
        let path = dir.config(body);
        let result = save(&path, layout("left", None), DISPLAY);
        assert!(matches!(result, Err(SaveError::Unsupported)), "{body}: {result:?}");
        assert_eq!(fs::read_to_string(&path).unwrap(), body);
    }
}

#[test]
fn an_unchanged_layout_is_not_written() {
    let dir = Dir::new();
    let path = dir.config("a = 1\n");
    save(&path, SplitConfig::default(), DISPLAY).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "a = 1\n");
}

#[test]
fn invalid_layouts_are_never_written() {
    let dir = Dir::new();
    let path = dir.config(FULL);
    for bad in [
        layout("side", Some(201)),
        layout("side", Some(2)),
        layout("bottom", Some(4000)),
        layout("off", Some(200)),
        SplitConfig::parse("side", ""),
    ] {
        assert!(matches!(save(&path, bad, DISPLAY), Err(SaveError::InvalidLayout)), "{bad:?}");
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), FULL);
}

#[test]
fn missing_and_read_only_paths_fail_cleanly() {
    let dir = Dir::new();
    let missing = dir.0.join("absent.conf");
    assert!(matches!(save(&missing, layout("left", None), DISPLAY), Err(SaveError::Missing)));
    assert!(dir.names().is_empty());

    let path = dir.config(FULL);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
    assert!(matches!(save(&path, layout("left", None), DISPLAY), Err(SaveError::ReadOnly)));
    assert_eq!(fs::read_to_string(&path).unwrap(), FULL);
    assert_eq!(dir.names(), ["catplay.conf"]);
}

#[test]
fn a_failed_write_leaves_the_original_and_no_temporary() {
    let dir = Dir::new();
    let path = dir.config(FULL);
    let metadata = fs::metadata(&path).unwrap();
    let result = replace(&path, &metadata, |file| {
        file.write_all(b"half a docu")?;
        Err(io::ErrorKind::StorageFull.into())
    });
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::StorageFull);
    assert_eq!(fs::read_to_string(&path).unwrap(), FULL);
    assert_eq!(dir.names(), ["catplay.conf"]);
}

#[test]
fn a_stale_temporary_mode_and_symlink_are_handled() {
    let dir = Dir::new();
    let path = dir.config(FULL);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    fs::write(dir.0.join(".catplay.conf.layout.tmp"), "interrupted").unwrap();
    let link = dir.0.join("link.conf");
    symlink(&path, &link).unwrap();

    let left = layout("left", None);
    save(&link, left, DISPLAY).unwrap();
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
    assert_eq!(load(&path), Some(left));
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o640);
    assert_eq!(dir.names(), ["catplay.conf", "link.conf"]);
}
