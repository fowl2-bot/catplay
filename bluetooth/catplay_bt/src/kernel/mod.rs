//! Experimental Linux kernel Bluetooth backend primitives.
mod bonds;
pub(crate) mod controller;
pub(crate) mod mgmt;
pub mod pairing;
mod sdp;
mod socket;
mod transport;
