//! Reusable Wi-Fi Direct legacy AP integration seam for the desktop receiver/app.
//!
//! This re-exports the runtime library API so the actual receiver can depend on
//! `catplay_desktop_receiver` feature `wifi-direct` (or depend on
//! `catplay_wifi_direct` directly) without using the feasibility probe crate.

pub use catplay_wifi_direct::{
    validate_config, AdapterIdentity, LegacyApConfig, LifecycleCallback, LifecycleError,
    LifecycleErrorKind, LifecycleEvent, LifecycleSnapshot, LifecycleState, LifecycleStateMachine,
    ObservedChannel, PublisherStatus,
};

#[cfg(windows)]
pub use catplay_wifi_direct::WindowsLegacyApLifecycle;
