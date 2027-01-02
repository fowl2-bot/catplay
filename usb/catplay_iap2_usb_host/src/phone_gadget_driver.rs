use std::{
    error::Error,
    fs::{self, File},
    io,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::Arc,
};

use catplay_util::spawn_blocking;
use log::{debug, trace, warn};

use catplay_iap2_usb::{GadgetError, GadgetResult, UdcHelper};

use crate::{AccessoryData, GadgetStatus};

fn read_as_string(path: &str) -> io::Result<String> {
    Ok(String::from_utf8_lossy(&fs::read(path)?).trim().to_string())
}

fn verify_function(udc: &str, path: &str) -> GadgetResult<()> {
    let function = read_as_string(path).map_err(|e| GadgetError::FailedUdcStatusCheck(e.into()))?;
    let function = function.trim();

    if !function.is_empty() && !function.starts_with("iphone") {
        return Err(GadgetError::UnexpectedGadgetFunction {
            udc: udc.into(),
            expected: "iphone".into(),
            found: function.into(),
        });
    }
    Ok(())
}

pub struct PhoneGadgetDriver {
    udc: String,
    ownership: bool,
    device_name: String,
    function_path: String,
}

#[derive(Debug, thiserror::Error, Clone, PartialEq)]
pub enum PhoneGadgetDriverError {
    #[error("Failed to load iPhone kernel driver: {0}")]
    DriverLoad(GadgetError),
    // #[error("Failed to unload iPhone kernel driver: {0}")]
    // DriverUnload(GadgetError),
    #[error("Failed to create new iPhone device: {0}")]
    Create(GadgetError),
    #[error("Failed to remove iPhone device: {0}")]
    Remove(GadgetError),

    #[error("Failed to bind iPhone device: {0}")]
    Bind(GadgetError),
    #[error("Failed to unbind iPhone device: {0}")]
    Unbind(GadgetError),
}

impl PhoneGadgetDriverError {
    fn into_arc(self) -> Arc<dyn Error + Send + Sync + 'static> {
        Arc::new(self) as _
    }
}

impl From<PhoneGadgetDriverError> for GadgetError {
    fn from(value: PhoneGadgetDriverError) -> Self {
        GadgetError::Other(value.into_arc().into())
    }
}

pub type PhoneGadgetDriverResult<T> = Result<T, PhoneGadgetDriverError>;

impl PhoneGadgetDriver {
    // const IPHONE_SERIAL: &str = "00008130000E044E384B1D3ADDDDDDDDDDDDDDDA";
    const PATH_SYS_CLASS_IPHONE: &str = "/sys/class/iphone";
    const PATH_SYS_CLASS_IPHONE_CREATE: &str = "/sys/class/iphone/create";
    const PATH_SYS_CLASS_IPHONE_REMOVE: &str = "/sys/class/iphone/remove";
    const PATH_SYS_CLASS_UDC: &str = "/sys/class/udc";
    const PATH_SEP: char = '/';
    const MAX_RS_NAME_LEN: usize = 128;

    fn iphone_param_path(device_name: &str, param: &str) -> String {
        let mut path = String::with_capacity(Self::PATH_SYS_CLASS_IPHONE.len() + device_name.len() + param.len() + 2);
        path.push_str(Self::PATH_SYS_CLASS_IPHONE);
        path.push(Self::PATH_SEP);
        path.push_str(device_name);
        path.push(Self::PATH_SEP);
        path.push_str(param);
        path
    }

    fn udc_function_path(udc: &str) -> String {
        let suffix = "function";
        let mut path = String::with_capacity(Self::PATH_SYS_CLASS_UDC.len() + udc.len() + suffix.len() + 2);
        path.push_str(Self::PATH_SYS_CLASS_UDC);
        path.push(Self::PATH_SEP);
        path.push_str(udc);
        path.push(Self::PATH_SEP);
        path.push_str(suffix);
        path
    }

    pub fn create(device_name: &str) -> GadgetResult<()> {
        let mut opts = File::options();
        opts.write(true);

        Ok(opts
            .open(Path::new(Self::PATH_SYS_CLASS_IPHONE_CREATE))?
            .write(device_name.as_bytes())
            .map(|_| ())?)
    }

    pub fn remove(device_name: &str) -> GadgetResult<()> {
        let mut opts = File::options();
        opts.write(true);

        Ok(opts
            .open(Path::new(Self::PATH_SYS_CLASS_IPHONE_REMOVE))?
            .write(device_name.as_bytes())
            .map(|_| ())?)
    }

    pub fn exists(device_name: &str) -> bool {
        Self::get_status(device_name).is_ok()
    }

    pub fn driver_loaded() -> bool {
        Path::new(Self::PATH_SYS_CLASS_IPHONE).exists()
    }

    pub fn set_param(device_name: &str, param: &str, value: &str) -> GadgetResult<()> {
        let mut opts = File::options();
        opts.write(true);

        debug!("set_param {device_name} {param} {value}");

        let path = Self::iphone_param_path(device_name, param);
        opts.open(path)
            .map_err(|e| GadgetError::FailedGadgetStatusCheck(e.into()))?
            .write(value.as_bytes())
            .map_err(|e| GadgetError::FailedGadgetStatusCheck(e.into()))
            .map(|_| ())
    }

    pub fn get_param(device_name: &str, param: &str) -> GadgetResult<String> {
        trace!("get_param {device_name} {param}");

        let path = Self::iphone_param_path(device_name, param);
        read_as_string(&path).map_err(|e| GadgetError::FailedGadgetStatusCheck(e.into()))
    }

    pub fn set_serial(device_name: &str, serial: &str) -> GadgetResult<()> {
        Self::set_param(device_name, "serial", serial)
    }

    pub fn set_binding(device_name: &str, bind: bool) -> GadgetResult<()> {
        Self::set_param(device_name, "bind", if bind { "1" } else { "0" })
    }

    pub fn set_udc(device_name: &str, udc: &str) -> GadgetResult<()> {
        Self::set_param(device_name, "udc", udc)
    }

    pub fn set_rs_name(device_name: &str, rs_name: &str) -> GadgetResult<()> {
        Self::validate_rs_name(rs_name)?;
        Self::set_param(device_name, "rs_name", rs_name)
    }

    pub fn get_udc(device_name: &str) -> GadgetResult<String> {
        Self::get_param(device_name, "udc")
    }

    pub fn get_rs_name(device_name: &str) -> GadgetResult<String> {
        Self::get_param(device_name, "rs_name")
    }

    pub fn get_serial(device_name: &str) -> GadgetResult<String> {
        Self::get_param(device_name, "serial")
    }

    pub fn get_status(device_name: &str) -> GadgetResult<GadgetStatus> {
        let status = Self::get_param(device_name, "status")?;
        Ok(match status.trim() {
            "initial" => GadgetStatus::Initial,
            "bind" => GadgetStatus::Bind,
            "enabled" => GadgetStatus::Enabled,
            "disabled" => GadgetStatus::Disabled,
            "roleswitch" => GadgetStatus::RoleSwitch { is_carplay: true },
            "roleswitchfailed" => GadgetStatus::RoleSwitchFailed,
            "unbind" => GadgetStatus::Unbind,
            "suspended" => GadgetStatus::Suspended,
            "accessory" => GadgetStatus::Accessory(AccessoryData {
                vid: Self::get_iap2_vendor_id(device_name)?,
                pid: Self::get_iap2_product_id(device_name)?,
                manufacturer: Self::get_iap2_manufacturer(device_name)?,
                product: Self::get_iap2_product(device_name)?,
                ncm: Some(Self::get_iap2_ifname(device_name)?),
            }),
            _ => GadgetStatus::Error(format!("unexpected g_iphone status: {}", status.trim()).into()),
        })
    }

    pub fn status_path(&self) -> String {
        Self::iphone_param_path(&self.device_name, "status")
    }

    // Accessory child nodes
    pub fn get_iap2_path(device_name: &str) -> GadgetResult<String> {
        let link = Self::iphone_param_path(device_name, "iap2_devnode");
        let target = fs::read_link(link).map_err(|e| GadgetError::FailedGadgetStatusCheck(e.into()))?;
        let name = target
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| name.starts_with("iap2-") && name[5..].bytes().all(|byte| byte.is_ascii_digit()) && name.len() > 5)
            .ok_or_else(|| {
                GadgetError::FailedGadgetStatusCheck(io::Error::new(io::ErrorKind::InvalidData, "invalid iAP2 sysfs link").into())
            })?;
        Ok(format!("/dev/{name}"))
    }

    pub fn get_iap2_ifname(device_name: &str) -> GadgetResult<String> {
        Self::get_param(device_name, "iap2_accessory/ifname")
    }

    pub fn get_iap2_vendor_id(device_name: &str) -> GadgetResult<String> {
        Self::get_param(device_name, "iap2_accessory/vendor_id")
    }

    pub fn get_iap2_product_id(device_name: &str) -> GadgetResult<String> {
        Self::get_param(device_name, "iap2_accessory/product_id")
    }

    pub fn get_iap2_manufacturer(device_name: &str) -> GadgetResult<String> {
        Self::get_param(device_name, "iap2_accessory/manufacturer")
    }

    pub fn get_iap2_product(device_name: &str) -> GadgetResult<String> {
        Self::get_param(device_name, "iap2_accessory/product")
    }

    fn override_rs_name_in(sys_root: &Path, udc: &str) -> Option<String> {
        UdcHelper::resolve_role_switch_name_in(sys_root, udc).filter(|rs_name| rs_name != udc)
    }

    fn apply_rs_name_at(attr_path: &Path, device_name: &str, rs_name: &str) -> GadgetResult<()> {
        Self::validate_rs_name(rs_name)?;
        if !attr_path.exists() {
            warn!(
                "g_iphone device '{device_name}' has no rs_name sysfs attribute at {}; relying on module fallback",
                attr_path.display()
            );
            return Ok(());
        }
        debug!("set_param {device_name} rs_name {rs_name}");
        File::options()
            .write(true)
            .open(attr_path)
            .map_err(|e| GadgetError::FailedGadgetStatusCheck(e.into()))?
            .write(rs_name.as_bytes())
            .map_err(|e| GadgetError::FailedGadgetStatusCheck(e.into()))
            .map(|_| ())
    }

    fn validate_optional_name(field: &str, value: &str) -> GadgetResult<()> {
        if value.is_empty() {
            return Ok(());
        }
        if !UdcHelper::is_valid_name(value) {
            return Err(GadgetError::OtherString(format!(
                "invalid g_iphone {field} value {value:?}: must match [A-Za-z0-9._:-], non-empty and not '.' or '..'"
            )));
        }
        Ok(())
    }

    fn validate_rs_name(rs_name: &str) -> GadgetResult<()> {
        if !UdcHelper::is_valid_name(rs_name) {
            return Err(GadgetError::OtherString(format!(
                "invalid g_iphone rs_name value {rs_name:?}: must match [A-Za-z0-9._:-], non-empty and not '.' or '..'"
            )));
        }
        if rs_name.len() >= Self::MAX_RS_NAME_LEN {
            return Err(GadgetError::OtherString(format!(
                "invalid g_iphone rs_name length {}: must be less than {} bytes",
                rs_name.len(),
                Self::MAX_RS_NAME_LEN
            )));
        }
        Ok(())
    }

    fn modprobe_args(device_name: &str, serial: &str, udc: &str, rs_name: &str) -> GadgetResult<Vec<String>> {
        Self::validate_optional_name("device_name", device_name)?;
        Self::validate_optional_name("iphone_serial", serial)?;
        Self::validate_optional_name("udc_name", udc)?;
        if !rs_name.is_empty() {
            Self::validate_rs_name(rs_name)?;
        }

        let mut args = vec!["g_iphone".to_string()];

        if !device_name.is_empty() {
            args.push(format!("device_name={:?}", device_name));
        }
        if !udc.is_empty() {
            args.push(format!("udc_name={:?}", udc));
        }
        if !serial.is_empty() {
            args.push(format!("iphone_serial={:?}", serial));
        }
        if !rs_name.is_empty() {
            args.push(format!("rs_name={rs_name}"));
        }

        Ok(args)
    }

    pub fn modprobe(device_name: &str, serial: &str, udc: &str) -> GadgetResult<()> {
        Self::modprobe_with_rs_name(device_name, serial, udc, "")
    }

    pub fn modprobe_with_rs_name(device_name: &str, serial: &str, udc: &str, rs_name: &str) -> GadgetResult<()> {
        let args = Self::modprobe_args(device_name, serial, udc, rs_name)?;
        let mut cmd = Command::new("/sbin/modprobe");
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        for arg in args {
            cmd.arg(arg);
        }

        let out = cmd.spawn()?.wait_with_output()?;
        debug!("modprobe stdout: {}", String::from_utf8_lossy(&out.stdout));
        debug!("modprobe stderr: {}", String::from_utf8_lossy(&out.stderr));

        if !out.status.success() {
            return Err(io::Error::other(format!(
                "unexpected modprobe exit code {}:\n{}",
                out.status.code().unwrap_or_default(),
                String::from_utf8_lossy(&out.stderr)
            ))
            .into());
        }

        Ok(())
    }

    pub fn rmmod() -> GadgetResult<()> {
        let mut cmd = Command::new("/sbin/rmmod");
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        cmd.arg("g_iphone");

        let out = cmd.spawn()?.wait_with_output()?;

        debug!("rmmod stdout: {}", String::from_utf8_lossy(&out.stdout));
        debug!("rmmod stderr: {}", String::from_utf8_lossy(&out.stderr));

        if !out.status.success() {
            return Err(io::Error::other(format!(
                "unexpected rmmod exit code {}:\n{}",
                out.status.code().unwrap_or_default(),
                String::from_utf8_lossy(&out.stderr)
            ))
            .into());
        }

        Ok(())
    }

    pub fn new(device_name: &str, take_over: bool, udc: &str) -> GadgetResult<Self> {
        let mut ownership = true;

        if Self::exists(device_name) && !take_over {
            Self::remove(device_name).map_err(PhoneGadgetDriverError::Remove)?;
        }

        if Self::exists(device_name) {
            debug!("Taking over device that already exists: {device_name}");
            ownership = false;
        } else {
            let rs_name = Self::override_rs_name_in(Path::new("/sys"), udc);
            if !Self::driver_loaded() {
                debug!("Attempting modprobe");
                Self::modprobe_with_rs_name("", "", "", rs_name.as_deref().unwrap_or(""))
                    .map_err(PhoneGadgetDriverError::DriverLoad)?;
            }
            debug!("Attempting to create device: {device_name}");
            Self::create(device_name).map_err(PhoneGadgetDriverError::Create)?;
            Self::set_udc(device_name, udc).map_err(PhoneGadgetDriverError::Create)?;
            if let Some(rs_name) = rs_name.as_deref() {
                let rs_path = Self::iphone_param_path(device_name, "rs_name");
                Self::apply_rs_name_at(Path::new(&rs_path), device_name, rs_name)
                    .map_err(PhoneGadgetDriverError::Create)?;
            }
        }

        let me = Self {
            udc: udc.into(),
            ownership,
            device_name: device_name.into(),
            function_path: Self::udc_function_path(udc),
        };
        Ok(me)
    }

    pub fn status(&self) -> GadgetStatus {
        if let Err(err) = verify_function(&self.udc, &self.function_path) {
            return GadgetStatus::Error(err);
        }

        match Self::get_status(&self.device_name) {
            Err(err) => GadgetStatus::Error(err),
            Ok(v) => v,
        }
    }

    pub fn unbind(&self) -> GadgetResult<()> {
        Ok(Self::set_binding(&self.device_name, false).map_err(PhoneGadgetDriverError::Unbind)?)
    }

    pub fn bind(&self) -> GadgetResult<()> {
        Ok(Self::set_binding(&self.device_name, true).map_err(PhoneGadgetDriverError::Bind)?)
    }

    pub fn unregister(&self) -> GadgetResult<()> {
        debug!("Unregistering the device");
        Ok(Self::remove(&self.device_name).map_err(PhoneGadgetDriverError::Remove)?)
    }

    pub async fn unbind_async(self: &Arc<Self>) -> GadgetResult<()> {
        let me = self.clone();
        spawn_blocking(move || me.unbind()).await.unwrap()
    }

    pub async fn bind_async(self: &Arc<Self>) -> GadgetResult<()> {
        let me = self.clone();
        spawn_blocking(move || me.bind()).await.unwrap()
    }
}

impl Drop for PhoneGadgetDriver {
    fn drop(&mut self) {
        debug!("PhoneGadgetDriver was dropped!");

        if self.ownership {
            let _ = self.unregister();
        }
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

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: Mutex<u64> = Mutex::new(0);
            let id = {
                let mut seq = SEQ.lock().unwrap();
                let id = *seq;
                *seq = id.wrapping_add(1);
                id
            };
            let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
            let path = std::env::temp_dir().join(format!("catplay-phone-driver-{label}-{}-{nanos}-{id}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn modprobe_args_include_unquoted_rs_name_when_present() {
        assert_eq!(
            PhoneGadgetDriver::modprobe_args("", "", "", "4100000.usb").unwrap(),
            vec!["g_iphone", "rs_name=4100000.usb"]
        );
        assert_eq!(
            PhoneGadgetDriver::modprobe_args("default", "SER", "musb-hdrc.2.auto", "4100000.usb").unwrap(),
            vec![
                "g_iphone",
                "device_name=\"default\"",
                "udc_name=\"musb-hdrc.2.auto\"",
                "iphone_serial=\"SER\"",
                "rs_name=4100000.usb",
            ]
        );
        assert_eq!(PhoneGadgetDriver::modprobe_args("", "", "", "").unwrap(), vec!["g_iphone"]);
        assert_eq!(
            PhoneGadgetDriver::modprobe_args("dev:1", "SER-1", "a_b:c-d.e", "4100000.usb").unwrap(),
            vec![
                "g_iphone",
                "device_name=\"dev:1\"",
                "udc_name=\"a_b:c-d.e\"",
                "iphone_serial=\"SER-1\"",
                "rs_name=4100000.usb",
            ]
        );
    }

    #[test]
    fn modprobe_and_set_rs_name_reject_unsafe_values() {
        let invalid = [
            "a b", "a\tb", "a\nb", "a\rb", "a'b", "a\"b", "a=b", "a\0b", "a\x01b", "a\x1bb", "a\x7fb", ".", "..", "a/b", "a@b",
        ];
        for value in invalid {
            assert!(
                PhoneGadgetDriver::modprobe_args(value, "", "", "").is_err(),
                "device_name accepted {value:?}"
            );
            assert!(
                PhoneGadgetDriver::modprobe_args("", value, "", "").is_err(),
                "iphone_serial accepted {value:?}"
            );
            assert!(
                PhoneGadgetDriver::modprobe_args("", "", value, "").is_err(),
                "udc_name accepted {value:?}"
            );
            assert!(
                PhoneGadgetDriver::modprobe_args("", "", "", value).is_err(),
                "rs_name accepted {value:?}"
            );
            assert!(
                PhoneGadgetDriver::set_rs_name("default", value).is_err(),
                "set_rs_name accepted {value:?}"
            );
        }

        for injected in [
            "4100000.usb device_name=evil",
            "4100000.usb\tudc_name=evil",
            "4100000.usb\niphone_serial=evil",
            "4100000.usb'device_name=evil",
            "4100000.usb\" device_name=evil",
            "4100000.usb=device_name=evil",
        ] {
            assert!(PhoneGadgetDriver::modprobe_with_rs_name("", "", "", injected).is_err());
        }
    }

    #[test]
    fn rs_name_length_must_be_below_128_bytes() {
        let max_ok = "a".repeat(127);
        let too_long = "a".repeat(128);

        assert!(PhoneGadgetDriver::modprobe_args("", "", "", &max_ok).is_ok());
        assert_eq!(
            PhoneGadgetDriver::modprobe_args("", "", "", &max_ok).unwrap(),
            vec!["g_iphone".to_string(), format!("rs_name={max_ok}")]
        );
        assert!(PhoneGadgetDriver::modprobe_args("", "", "", &too_long).is_err());
        assert!(PhoneGadgetDriver::modprobe_with_rs_name("", "", "", &too_long).is_err());
        assert!(PhoneGadgetDriver::set_rs_name("default", &too_long).is_err());
    }

    #[test]
    fn apply_rs_name_rejects_invalid_values_before_path_access() {
        for value in ["", ".", "..", "a b", "a'b", "a=b", "a\nb"] {
            let tmp = TempDir::new("invalid-apply");
            let attr = tmp.0.join("rs_name");
            let err = PhoneGadgetDriver::apply_rs_name_at(&attr, "default", value).unwrap_err();
            assert!(
                matches!(err, GadgetError::OtherString(ref msg) if msg.contains("invalid g_iphone rs_name")),
                "unexpected error for {value:?}: {err:?}"
            );
        }
    }

    #[test]
    fn override_rs_name_only_returned_when_different_from_udc() {
        let tmp = TempDir::new("override");
        let sys = &tmp.0;
        fs::create_dir_all(sys.join("class/usb_role/ci_hdrc.1-role-switch")).unwrap();
        fs::write(sys.join("class/usb_role/ci_hdrc.1-role-switch/role"), "device\n").unwrap();
        assert_eq!(PhoneGadgetDriver::override_rs_name_in(sys, "ci_hdrc.1"), None);

        let glue_dir = sys.join("devices/platform/soc/4100000.usb");
        let udc_dev_dir = glue_dir.join("musb-hdrc.2.auto");
        let rs_dir = glue_dir.join("usb_role/4100000.usb-role-switch");
        fs::create_dir_all(&udc_dev_dir).unwrap();
        fs::create_dir_all(&rs_dir).unwrap();
        fs::write(rs_dir.join("role"), "device\n").unwrap();
        symlink(&rs_dir, sys.join("class/usb_role/4100000.usb-role-switch")).unwrap();
        fs::create_dir_all(sys.join("class/udc/musb-hdrc.2.auto")).unwrap();
        symlink(&udc_dev_dir, sys.join("class/udc/musb-hdrc.2.auto/device")).unwrap();

        assert_eq!(
            PhoneGadgetDriver::override_rs_name_in(sys, "musb-hdrc.2.auto").as_deref(),
            Some("4100000.usb")
        );
        assert_eq!(PhoneGadgetDriver::override_rs_name_in(sys, "dummy_udc.0"), None);
    }

    #[test]
    fn apply_rs_name_writes_when_present_and_tolerates_missing_attr() {
        let tmp = TempDir::new("apply");
        let missing = tmp.0.join("rs_name_missing");
        PhoneGadgetDriver::apply_rs_name_at(&missing, "default", "4100000.usb").unwrap();

        let attr = tmp.0.join("rs_name");
        fs::write(&attr, "").unwrap();
        PhoneGadgetDriver::apply_rs_name_at(&attr, "default", "4100000.usb").unwrap();
        assert_eq!(fs::read_to_string(&attr).unwrap(), "4100000.usb");
    }
}
