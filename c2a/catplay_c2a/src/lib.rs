#![recursion_limit = "256"]

mod config;
mod cp_output_manager;
mod homekit_manager;
mod main_init;
mod mfi_manager;
mod now_playing_source;
mod os_clock;
mod phone_control;
pub mod phone_picker;
mod prod_gadget;
pub mod proxy;
mod ui;

pub mod airplay;
pub mod airplay_adapter;
pub mod airplay_audio;
pub mod airplay_audio_bridge;
pub mod airplay_audio_output;
pub mod airplay_authenticated;
pub mod airplay_bridge;
pub mod airplay_owner_port;
pub mod audiov2;

pub use config::*;
pub use cp_output_manager::*;
pub use homekit_manager::*;
pub use main_init::*;
pub use mfi_manager::*;
pub use prod_gadget::*;

pub mod event_history;
pub mod headunit_diagnostics;
pub mod headunit_inventory;
pub mod headunit_video_profile;
pub mod idle_gap;
pub mod idr_gate;
pub mod input_tester;
pub mod media_api;
/// Source model for the split-screen media card. Fed over wireless CarPlay when `CATPLAY_NOW_PLAYING=1`.
pub use catplay_carplay::album_art;
/// Passive call state, fed by the same session as Now Playing.
pub use catplay_carplay::call_state;
/// Passive telemetry stores, fed by the same session when `CATPLAY_TELEMETRY=1`.
pub use catplay_carplay::comms_status;
pub use catplay_carplay::device_time;
pub use catplay_carplay::location_nmea;
pub use catplay_carplay::now_playing;
pub use catplay_carplay::power_status;
pub use catplay_carplay::route_guidance;
pub use catplay_carplay::unknown_protocol;
pub use now_playing_source::{
    album_art_snapshot, comms_status_snapshot, device_time_snapshot, live_widget_card_context, live_widget_fingerprint,
    live_widget_fingerprint_for, location_snapshot, now_playing_snapshot, power_status_snapshot, route_guidance_snapshot,
};
pub mod layout_config;
pub mod proxy_rpc;
pub mod split_screen;
pub mod status;
pub mod status_export;
pub mod system_diagnostics;
pub mod widget_album_art;
pub mod widget_cards;
pub mod widget_strip_render;

pub mod audio_diagnostics;

/// Experimental offline-only H.264 bottom-strip bitstream splicing diagnostics.
pub mod bitstream_splice;

pub mod audio_pipeline;
