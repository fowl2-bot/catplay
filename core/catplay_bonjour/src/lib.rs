mod backend;
mod bonjour;
mod entry;
mod entry_handle;
mod error;
mod handler;
mod handler_watch;
mod interface;
#[cfg(any(target_os = "windows", test))]
mod native_policy;
mod portable;

#[cfg(target_os = "windows")]
mod native;

pub(crate) use backend::{MdnsBackend, RegistrationToken, is_terminal, mark_status, status_of};
#[cfg(feature = "mdns-sd")]
pub(crate) use backend::TrackedRegistration;
pub use backend::{BackendEvent, BackendSelector, ReannounceOutcome, RegistrationStatus, configured_iface_backend};
pub use bonjour::*;
pub use entry::*;
pub use entry_handle::*;
pub use error::*;
pub use handler::*;
pub(crate) use handler_watch::*;

pub mod raw;
