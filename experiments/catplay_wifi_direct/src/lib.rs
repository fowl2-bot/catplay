//! Reusable Windows Wi-Fi Direct legacy AP lifecycle for CatPlay desktop receiver/app.
//!
//! This crate provides the actual WinRT `WiFiDirectAdvertisementPublisher`
//! legacy AP lifecycle behind `cfg(windows)`, plus a cross-platform synthetic
//! state machine for tests and control surfaces.
//!
//! No live radio activation is performed by tests. `WindowsLegacyApLifecycle::start()`
//! is an explicit live radio action.

pub mod lifecycle;

pub use lifecycle::{
    validate_config, AdapterIdentity, LegacyApConfig, LifecycleCallback, LifecycleError,
    LifecycleErrorKind, LifecycleEvent, LifecycleSnapshot, LifecycleState, LifecycleStateMachine,
    ObservedChannel, PublisherStatus,
};

#[cfg(windows)]
pub use lifecycle::WindowsLegacyApLifecycle;
