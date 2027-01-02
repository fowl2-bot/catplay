use std::{
    fs, io,
    path::{Path, PathBuf},
};

use log::warn;

const ROLE_SWITCH_SUFFIX: &str = "-role-switch";
const MAX_ROLE_SWITCH_PARENT_DEPTH: usize = 2;

pub struct UdcHelper {}

impl UdcHelper {
    pub fn requires_udc(phone: bool, pinned: bool) -> bool {
        (phone && !pinned) || (!phone && pinned)
    }

    pub fn resolve_udc_name(udc: Option<&str>) -> io::Result<Option<String>> {
        let ret = match udc {
            None => Self::default_udc_name().ok(),
            Some(udc) => Some(Self::select_requested_udc(udc, Self::udc_names()?)?),
        };
        Ok(ret)
    }

    /// Resolve the `/sys/class/usb_role/<entry>/role` path controlling `udc`.
    ///
    /// Checks the direct `{udc}-role-switch` entry first, then walks the UDC's
    /// immediate sysfs controller ancestors (e.g. sunxi MUSB glue devices such
    /// as `4100000.usb` hosting child UDC `musb-hdrc.2.auto`).
    pub fn resolve_role_switch_role_path(udc: &str) -> Option<PathBuf> {
        Self::resolve_role_switch_entry_in(Path::new("/sys"), udc).map(|(_, path)| path)
    }

    /// Resolve the `g_iphone` `rs_name` stem (without the `-role-switch` suffix)
    /// controlling `udc`. Returns `None` if no unambiguous `-role-switch` entry
    /// is found.
    pub fn resolve_role_switch_name(udc: &str) -> Option<String> {
        Self::resolve_role_switch_name_in(Path::new("/sys"), udc)
    }

    #[doc(hidden)]
    pub fn resolve_role_switch_role_path_in(sys_root: &Path, udc: &str) -> Option<PathBuf> {
        Self::resolve_role_switch_entry_in(sys_root, udc).map(|(_, path)| path)
    }

    #[doc(hidden)]
    pub fn resolve_role_switch_name_in(sys_root: &Path, udc: &str) -> Option<String> {
        let (entry_name, _) = Self::resolve_role_switch_entry_in(sys_root, udc)?;
        entry_name.strip_suffix(ROLE_SWITCH_SUFFIX).filter(|s| !s.is_empty()).map(str::to_owned)
    }

    /// Strict ASCII name allowlist for sysfs UDC/role-switch/device names.
    pub fn is_valid_name(name: &str) -> bool {
        !name.is_empty()
            && name != "."
            && name != ".."
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    }

    fn is_valid_udc_name(udc: &str) -> bool {
        Self::is_valid_name(udc)
    }

    fn is_bus_boundary(dir: &Path) -> bool {
        let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
            return true;
        };
        matches!(name, "platform" | "soc" | "devices" | "sys" | "class") || name.starts_with("soc@")
    }

    fn resolve_role_switch_entry_in(sys_root: &Path, udc: &str) -> Option<(String, PathBuf)> {
        if !Self::is_valid_udc_name(udc) {
            return None;
        }

        let class_usb_role = sys_root.join("class").join("usb_role");
        let direct_name = format!("{udc}{ROLE_SWITCH_SUFFIX}");
        let direct_role = class_usb_role.join(&direct_name).join("role");
        if direct_role.exists() {
            return Some((direct_name, direct_role));
        }

        let udc_dev = sys_root.join("class").join("udc").join(udc).join("device");
        let devices_root = fs::canonicalize(sys_root.join("devices")).ok();
        let mut current = fs::canonicalize(&udc_dev).ok()?;

        for depth in 0..=MAX_ROLE_SWITCH_PARENT_DEPTH {
            if depth > 0 {
                if Self::is_bus_boundary(&current) {
                    break;
                }
                if let Some(root) = devices_root.as_deref()
                    && current == root
                {
                    break;
                }
            }

            let usb_role_dir = current.join("usb_role");
            if usb_role_dir.is_dir() {
                let mut candidates = Vec::new();
                if let Ok(entries) = fs::read_dir(&usb_role_dir) {
                    for entry in entries.flatten() {
                        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                            continue;
                        };
                        if !Self::is_valid_udc_name(&name) {
                            continue;
                        }
                        let role_path = class_usb_role.join(&name).join("role");
                        if role_path.exists() {
                            candidates.push((name, role_path));
                        }
                    }
                }
                candidates.sort_by(|a, b| a.0.cmp(&b.0));

                return match candidates.len() {
                    0 => None,
                    1 => candidates.into_iter().next(),
                    _ => {
                        let expected = current
                            .file_name()
                            .and_then(|n| n.to_str())
                            .map(|n| format!("{n}{ROLE_SWITCH_SUFFIX}"));
                        if let Some(expected) = expected
                            && let Some(matched) = candidates.into_iter().find(|(name, _)| name == &expected)
                        {
                            Some(matched)
                        } else {
                            warn!(
                                "Ambiguous usb_role switches for UDC {udc} under {}; refusing to guess",
                                current.display()
                            );
                            None
                        }
                    }
                };
            }

            let Some(parent) = current.parent() else {
                break;
            };
            current = parent.to_path_buf();
        }

        None
    }

    /// Never silently substitute a different controller if a board has
    /// explicitly requested one. A missing controller is a setup error.
    fn select_requested_udc(requested: &str, udcs: Vec<String>) -> io::Result<String> {
        udcs.into_iter().find(|name| name == requested).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, format!("requested UDC '{requested}' is unavailable"))
        })
    }

    fn udc_names() -> io::Result<Vec<String>> {
        let class_dir = Path::new("/sys/class");
        if !class_dir.is_dir() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "sysfs is not available"));
        }

        let udc_dir = class_dir.join("udc");
        if !udc_dir.is_dir() {
            return Ok(Vec::new());
        }

        let mut udcs = Vec::new();
        for entry in fs::read_dir(&udc_dir)? {
            let Ok(entry) = entry else { continue };
            if let Some(name) = Self::path_file_name(entry.path()) {
                udcs.push(name);
            }
        }

        Ok(udcs)
    }

    fn default_udc_name() -> io::Result<String> {
        let mut udcs = Self::udc_names()?;
        udcs.sort();
        udcs.into_iter()
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no USB device controller (UDC) available"))
    }

    fn path_file_name(path: PathBuf) -> Option<String> {
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
    }
}

#[cfg(test)]
mod runtime_udc_selection_tests {
    use std::{
        os::unix::fs::symlink,
        sync::Mutex,
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::*;

    struct TempSysfs(PathBuf);

    impl TempSysfs {
        fn new(label: &str) -> Self {
            static SEQ: Mutex<u64> = Mutex::new(0);
            let id = {
                let mut seq = SEQ.lock().unwrap();
                let id = *seq;
                *seq = id.wrapping_add(1);
                id
            };
            let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
            let path = std::env::temp_dir().join(format!("catplay-udc-helper-{label}-{}-{nanos}-{id}", std::process::id()));
            fs::create_dir_all(path.join("class/usb_role")).unwrap();
            fs::create_dir_all(path.join("class/udc")).unwrap();
            fs::create_dir_all(path.join("devices/platform/soc")).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn register_role_switch(&self, device_dir: &Path, entry_name: &str) -> PathBuf {
            let rs_dir = device_dir.join("usb_role").join(entry_name);
            fs::create_dir_all(&rs_dir).unwrap();
            let role_file = rs_dir.join("role");
            fs::write(&role_file, "device\n").unwrap();
            symlink(&rs_dir, self.0.join("class/usb_role").join(entry_name)).unwrap();
            role_file
        }

        fn link_udc_device(&self, udc: &str, udc_dev_dir: &Path) {
            fs::create_dir_all(udc_dev_dir).unwrap();
            let class_udc = self.0.join("class/udc").join(udc);
            fs::create_dir_all(&class_udc).unwrap();
            symlink(udc_dev_dir, class_udc.join("device")).unwrap();
        }
    }

    impl Drop for TempSysfs {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn explicitly_missing_udc_does_not_fall_back_to_other_controller() {
        let udcs = vec!["musb-hdrc.0.auto".to_string(), "musb-hdrc.1.auto".to_string()];
        let err = UdcHelper::select_requested_udc("musb-hdrc.2.auto", udcs).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn explicitly_selected_udc_is_preserved() {
        let udcs = vec!["musb-hdrc.0.auto".to_string(), "musb-hdrc.1.auto".to_string()];
        assert_eq!(UdcHelper::select_requested_udc("musb-hdrc.1.auto", udcs).unwrap(), "musb-hdrc.1.auto");
    }

    #[test]
    fn resolves_direct_role_switch_by_udc_name() {
        let sys = TempSysfs::new("direct");
        let rs_dir = sys.path().join("class/usb_role/ci_hdrc.1-role-switch");
        fs::create_dir_all(&rs_dir).unwrap();
        fs::write(rs_dir.join("role"), "device\n").unwrap();

        assert_eq!(
            UdcHelper::resolve_role_switch_role_path_in(sys.path(), "ci_hdrc.1"),
            Some(rs_dir.join("role"))
        );
        assert_eq!(
            UdcHelper::resolve_role_switch_name_in(sys.path(), "ci_hdrc.1").as_deref(),
            Some("ci_hdrc.1")
        );
    }

    #[test]
    fn resolves_parent_glue_role_switch_for_v851se_and_v821() {
        let sys = TempSysfs::new("parent");
        for (glue, udc) in [
            ("4100000.usb", "musb-hdrc.2.auto"),
            ("44100000.usb", "musb-hdrc.1.auto"),
        ] {
            let glue_dir = sys.path().join("devices/platform/soc").join(glue);
            let udc_dev_dir = glue_dir.join(udc);
            let entry = format!("{glue}-role-switch");
            sys.register_role_switch(&glue_dir, &entry);
            sys.link_udc_device(udc, &udc_dev_dir);

            assert_eq!(
                UdcHelper::resolve_role_switch_role_path_in(sys.path(), udc),
                Some(sys.path().join("class/usb_role").join(&entry).join("role"))
            );
            assert_eq!(UdcHelper::resolve_role_switch_name_in(sys.path(), udc).as_deref(), Some(glue));
        }
    }

    #[test]
    fn resolves_grandchild_gadget_device_to_glue_role_switch() {
        let sys = TempSysfs::new("grandchild");
        let glue_dir = sys.path().join("devices/platform/soc/4100000.usb");
        let gadget_dir = glue_dir.join("musb-hdrc.2.auto/gadget.0");
        sys.register_role_switch(&glue_dir, "4100000.usb-role-switch");
        sys.link_udc_device("musb-hdrc.2.auto", &gadget_dir);

        assert_eq!(
            UdcHelper::resolve_role_switch_name_in(sys.path(), "musb-hdrc.2.auto").as_deref(),
            Some("4100000.usb")
        );
    }

    #[test]
    fn fails_closed_on_ambiguous_role_switches_without_matching_parent_name() {
        let sys = TempSysfs::new("ambiguous");
        let glue_dir = sys.path().join("devices/platform/soc/4100000.usb");
        let udc_dev_dir = glue_dir.join("musb-hdrc.2.auto");
        sys.register_role_switch(&glue_dir, "port-a-role-switch");
        sys.register_role_switch(&glue_dir, "port-b-role-switch");
        sys.link_udc_device("musb-hdrc.2.auto", &udc_dev_dir);

        assert_eq!(UdcHelper::resolve_role_switch_role_path_in(sys.path(), "musb-hdrc.2.auto"), None);
        assert_eq!(UdcHelper::resolve_role_switch_name_in(sys.path(), "musb-hdrc.2.auto"), None);
    }

    #[test]
    fn prefers_ancestor_named_role_switch_when_multiple_exist() {
        let sys = TempSysfs::new("multiple-named");
        let glue_dir = sys.path().join("devices/platform/soc/4100000.usb");
        let udc_dev_dir = glue_dir.join("musb-hdrc.2.auto");
        sys.register_role_switch(&glue_dir, "aux-role-switch");
        sys.register_role_switch(&glue_dir, "4100000.usb-role-switch");
        sys.link_udc_device("musb-hdrc.2.auto", &udc_dev_dir);

        assert_eq!(
            UdcHelper::resolve_role_switch_name_in(sys.path(), "musb-hdrc.2.auto").as_deref(),
            Some("4100000.usb")
        );
    }

    #[test]
    fn custom_entry_without_suffix_returns_role_path_only() {
        let sys = TempSysfs::new("nosuffix");
        let glue_dir = sys.path().join("devices/platform/soc/4100000.usb");
        let udc_dev_dir = glue_dir.join("musb-hdrc.2.auto");
        sys.register_role_switch(&glue_dir, "custom-switch");
        sys.link_udc_device("musb-hdrc.2.auto", &udc_dev_dir);

        assert_eq!(
            UdcHelper::resolve_role_switch_role_path_in(sys.path(), "musb-hdrc.2.auto"),
            Some(sys.path().join("class/usb_role/custom-switch/role"))
        );
        assert_eq!(UdcHelper::resolve_role_switch_name_in(sys.path(), "musb-hdrc.2.auto"), None);
    }

    #[test]
    fn stops_before_bus_boundary_and_rejects_traversal_names() {
        let sys = TempSysfs::new("boundary");
        let soc_dir = sys.path().join("devices/platform/soc");
        let udc_dev_dir = soc_dir.join("musb-hdrc.2.auto");
        sys.register_role_switch(&soc_dir, "other-role-switch");
        sys.link_udc_device("musb-hdrc.2.auto", &udc_dev_dir);

        assert_eq!(UdcHelper::resolve_role_switch_role_path_in(sys.path(), "musb-hdrc.2.auto"), None);
        for invalid in [
            "",
            ".",
            "..",
            "../musb",
            "a/b",
            "a\0b",
            "a b",
            "a\tb",
            "a\nb",
            "a\rb",
            "a'b",
            "a\"b",
            "a=b",
            "a\x1bb",
            "a\x7fb",
            "a@b",
        ] {
            assert!(!UdcHelper::is_valid_name(invalid), "accepted invalid name {invalid:?}");
            assert_eq!(UdcHelper::resolve_role_switch_role_path_in(sys.path(), invalid), None);
        }
        for valid in ["musb-hdrc.2.auto", "ci_hdrc.1", "4100000.usb", "a_b:c-d.e", "A0"] {
            assert!(UdcHelper::is_valid_name(valid), "rejected valid name {valid:?}");
        }
    }

    #[test]
    fn stops_before_addressed_soc_bus_boundary() {
        let sys = TempSysfs::new("boundary-soc-at");
        let soc_dir = sys.path().join("devices/platform/soc@3000000");
        let udc_dev_dir = soc_dir.join("musb-hdrc.2.auto");
        sys.register_role_switch(&soc_dir, "4100000.usb-role-switch");
        sys.link_udc_device("musb-hdrc.2.auto", &udc_dev_dir);

        assert_eq!(UdcHelper::resolve_role_switch_role_path_in(sys.path(), "musb-hdrc.2.auto"), None);
        assert_eq!(UdcHelper::resolve_role_switch_name_in(sys.path(), "musb-hdrc.2.auto"), None);
    }

    #[test]
    fn ignores_role_switch_entry_missing_class_role_file() {
        let sys = TempSysfs::new("missing-class-role");
        let glue_dir = sys.path().join("devices/platform/soc/4100000.usb");
        let udc_dev_dir = glue_dir.join("musb-hdrc.2.auto");
        fs::create_dir_all(glue_dir.join("usb_role/4100000.usb-role-switch")).unwrap();
        sys.link_udc_device("musb-hdrc.2.auto", &udc_dev_dir);

        assert_eq!(UdcHelper::resolve_role_switch_role_path_in(sys.path(), "musb-hdrc.2.auto"), None);
    }
}
