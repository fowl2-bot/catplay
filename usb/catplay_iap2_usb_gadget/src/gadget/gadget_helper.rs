use std::{fs, io, path::Path};

use catplay_iap2_usb::UdcHelper;
use log::{debug, warn};
use usb_gadget::{Udc, default_udc, remove_all, udcs, unbind_all};

use crate::gadget::OtgRole;

pub struct GadgetHelper {}

impl GadgetHelper {
    pub fn resolve_udc(udc: Option<&str>) -> io::Result<Option<Udc>> {
        let ret = match udc {
            None => default_udc().ok(),
            Some(udc) => udcs()?.into_iter().find(|u| *u.name() == *udc),
        };
        Ok(ret)
    }

    pub fn requires_udc(phone: bool, pinned: bool) -> bool {
        (phone && !pinned) || (!phone && pinned)
    }

    /// Not needed for DWC2 OTG, but required for ci_hdrc and sunxi MUSB glue role switches.
    pub fn change_usb_otg_role(udc: &str, gadget: OtgRole) -> io::Result<bool> {
        Self::change_usb_otg_role_in(Path::new("/sys"), udc, gadget)
    }

    pub fn get_usb_otg_role(udc: &str) -> io::Result<Option<Option<bool>>> {
        Self::get_usb_otg_role_in(Path::new("/sys"), udc)
    }

    fn change_usb_otg_role_in(sys_root: &Path, udc: &str, gadget: OtgRole) -> io::Result<bool> {
        let role = match gadget {
            OtgRole::Gadget => "device",
            OtgRole::Host => "host",
            OtgRole::None => "none",
        };
        let Some(path) = UdcHelper::resolve_role_switch_role_path_in(sys_root, udc) else {
            warn!("Role switch to {role} was impossible for UDC {udc} (likely auto-managed by kernel)");
            return Ok(false);
        };

        debug!("Starting OTG role switch ({}) -> {role}", path.display());
        fs::write(&path, role).inspect_err(|err| warn!("Role switch to {role} resulted in error: {err}"))?;
        warn!("Role switch to {role} was successful");
        Ok(true)
    }

    fn get_usb_otg_role_in(sys_root: &Path, udc: &str) -> io::Result<Option<Option<bool>>> {
        let Some(path) = UdcHelper::resolve_role_switch_role_path_in(sys_root, udc) else {
            return Ok(None);
        };

        let role = String::from_utf8_lossy(&fs::read(path)?).to_string();
        match role.as_str().trim() {
            "device" => Ok(Some(Some(true))),
            "host" => Ok(Some(Some(false))),
            "none" => Ok(Some(None)),
            _ => Err(io::Error::other(format!("unexpected OTG role: {}", role))),
        }
    }

    /// Cleanup gadgets in case the app crashed and restarted.
    pub fn cleanup_once() -> io::Result<()> {
        unbind_all()?;
        remove_all()
    }
}

#[cfg(test)]
mod tests {
    use std::{
        os::unix::fs::symlink,
        path::PathBuf,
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
            let path = std::env::temp_dir().join(format!("catplay-gadget-helper-{label}-{}-{nanos}-{id}", std::process::id()));
            fs::create_dir_all(path.join("class/usb_role")).unwrap();
            fs::create_dir_all(path.join("class/udc")).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn add_parent_glue(&self, glue: &str, udc: &str, initial_role: &str) -> PathBuf {
            let glue_dir = self.0.join("devices/platform/soc").join(glue);
            let udc_dev_dir = glue_dir.join(udc);
            let rs_name = format!("{glue}-role-switch");
            let rs_dir = glue_dir.join("usb_role").join(&rs_name);
            fs::create_dir_all(&udc_dev_dir).unwrap();
            fs::create_dir_all(&rs_dir).unwrap();
            let role_file = rs_dir.join("role");
            fs::write(&role_file, initial_role).unwrap();
            symlink(&rs_dir, self.0.join("class/usb_role").join(&rs_name)).unwrap();
            let class_udc = self.0.join("class/udc").join(udc);
            fs::create_dir_all(&class_udc).unwrap();
            symlink(&udc_dev_dir, class_udc.join("device")).unwrap();
            role_file
        }

        fn add_direct_role_switch(&self, udc: &str, initial_role: &str) -> PathBuf {
            let rs_name = format!("{udc}-role-switch");
            let rs_dir = self.0.join("class/usb_role").join(&rs_name);
            fs::create_dir_all(&rs_dir).unwrap();
            let role_file = rs_dir.join("role");
            fs::write(&role_file, initial_role).unwrap();
            role_file
        }
    }

    impl Drop for TempSysfs {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn v851se_yunlian_musb_child_uses_parent_role_switch() {
        let sys = TempSysfs::new("yunlian");
        let role_file = sys.add_parent_glue("4100000.usb", "musb-hdrc.2.auto", "device\n");

        assert_eq!(
            GadgetHelper::get_usb_otg_role_in(sys.path(), "musb-hdrc.2.auto").unwrap(),
            Some(Some(true))
        );
        assert!(GadgetHelper::change_usb_otg_role_in(sys.path(), "musb-hdrc.2.auto", OtgRole::Host).unwrap());
        assert_eq!(fs::read_to_string(&role_file).unwrap(), "host");
        assert_eq!(
            GadgetHelper::get_usb_otg_role_in(sys.path(), "musb-hdrc.2.auto").unwrap(),
            Some(Some(false))
        );
        assert!(GadgetHelper::change_usb_otg_role_in(sys.path(), "musb-hdrc.2.auto", OtgRole::None).unwrap());
        assert_eq!(
            GadgetHelper::get_usb_otg_role_in(sys.path(), "musb-hdrc.2.auto").unwrap(),
            Some(None)
        );
    }

    #[test]
    fn direct_role_switch_board_keeps_working() {
        let sys = TempSysfs::new("direct");
        let role_file = sys.add_direct_role_switch("ci_hdrc.1", "host\n");

        assert_eq!(
            GadgetHelper::get_usb_otg_role_in(sys.path(), "ci_hdrc.1").unwrap(),
            Some(Some(false))
        );
        assert!(GadgetHelper::change_usb_otg_role_in(sys.path(), "ci_hdrc.1", OtgRole::Gadget).unwrap());
        assert_eq!(fs::read_to_string(&role_file).unwrap(), "device");
    }

    #[test]
    fn missing_role_switch_returns_none_and_false() {
        let sys = TempSysfs::new("missing");

        assert_eq!(GadgetHelper::get_usb_otg_role_in(sys.path(), "dummy_udc.0").unwrap(), None);
        assert!(!GadgetHelper::change_usb_otg_role_in(sys.path(), "dummy_udc.0", OtgRole::Host).unwrap());
    }
}
