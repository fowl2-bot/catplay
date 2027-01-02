mod bonjour_entry;
pub(crate) mod features;
mod os_build_version;

pub use bonjour_entry::*;
pub use features::*;
pub use os_build_version::*;

pub const AIRPLAY_SDK_VERSION: &str = "320.20";

// pub const AIRPLAY_TX_SDK_VERSION: &str = "925.5.1";
// pub const AIRPLAY_TX_SDK_USER_AGENT: &str = "AirPlay/925.5.1";
// pub const AIRPLAY_TX_IOS_BUILD: &str = "23A355";
// pub const AIRPLAY_TX_IOS_VERSION: &str = "26.0.1";
// pub const AIRPLAY_TX_IOS_MODEL: &str = "iPhone16,2";
// pub const AIRPLAY_TX_IOS_BOARD: &str = "D84AP";

pub const AIRPLAY_TX_SDK_VERSION: &str = "566.25.21";
pub const AIRPLAY_TX_SDK_USER_AGENT: &str = "AirPlay/566.25.21";
pub const AIRPLAY_TX_IOS_BUILD: &str = "19A404";
pub const AIRPLAY_TX_IOS_VERSION: &str = "15.0.2";
pub const AIRPLAY_TX_IOS_MODEL: &str = "iPhone8.1";
pub const AIRPLAY_TX_IOS_BOARD: &str = "D84AP";
