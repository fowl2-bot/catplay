use std::{
    fs, io,
    path::{Path, PathBuf},
};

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
    use super::*;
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
}
