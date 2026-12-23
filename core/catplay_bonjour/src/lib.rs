mod backend;
mod bonjour;
mod entry;
mod entry_handle;
mod error;
mod handler;
mod handler_watch;
#[cfg(any(test, feature = "mdns-sd", target_os = "windows"))]
mod interface;
#[cfg(any(target_os = "windows", test))]
mod native_policy;
#[cfg(any(test, feature = "mdns-sd", target_os = "windows"))]
mod portable;

#[cfg(target_os = "windows")]
mod native;

#[cfg(feature = "mdns-sd")]
pub(crate) use backend::TrackedRegistration;
pub(crate) use backend::{BackendEvent, MdnsBackend};
pub use backend::{BackendSelector, ReannounceOutcome, RegistrationStatus, configured_iface_backend};
pub use bonjour::*;
pub use entry::*;
pub use entry_handle::*;
pub use error::*;
pub use handler::*;
pub(crate) use handler_watch::*;

pub mod raw;
