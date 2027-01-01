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
pub mod idr_gate;
pub mod input_tester;
/// Source model for the split-screen media card. Fed over wireless CarPlay when `CATPLAY_NOW_PLAYING=1`.
pub use catplay_carplay::now_playing;
pub use catplay_carplay::device_time;
pub use now_playing_source::device_time_snapshot;
/// Passive call state, fed by the same session as Now Playing.
pub use catplay_carplay::call_state;
pub mod proxy_rpc;
pub mod layout_config;
pub mod split_screen;
pub mod status;
pub mod status_export;
pub mod system_diagnostics;

pub mod audio_diagnostics;

pub mod audio_pipeline;
