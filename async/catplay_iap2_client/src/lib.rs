mod csm_client;
mod csm_client_handle;
mod csm_files;
mod csm_remote;
mod csm_session;
mod csm_session_error;
mod csm_session_status;

pub mod tokio;

/// Maximum accepted incoming file transfer payload (256 KiB), matching
/// `catplay_carplay::album_art::MAX_ARTWORK_BYTES`. Larger offers are rejected
/// before any buffer is allocated.
pub const MAX_FILE_TRANSFER_BYTES: usize = 256 * 1024;

pub use csm_client::*;
pub use csm_client_handle::*;
pub use csm_files::*;
pub use csm_remote::*;
pub use csm_session::*;
pub use csm_session_error::*;
pub use csm_session_status::*;
