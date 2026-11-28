//! Experimental Linux kernel Bluetooth backend primitives.
mod bonds;
pub(crate) mod controller;
pub(crate) mod mgmt;
mod pairing;
mod sdp;
mod socket;
mod transport;
