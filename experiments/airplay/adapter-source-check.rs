extern crate self as catplay_carplay;
#[path = "../../c2a/catplay_c2a/src/airplay/mod.rs"]
pub mod airplay;
#[path = "../../c2a/catplay_c2a/src/airplay_adapter.rs"]
pub mod airplay_adapter;
#[path = "../../carplay/catplay_carplay/src/video/avcc.rs"]
pub mod avcc;
#[path = "../../carplay/catplay_carplay/src/video/avcc_extended.rs"]
pub mod avcc_extended;
#[path = "../../carplay/catplay_carplay/src/video/nal.rs"]
pub mod nal;
#[path = "../../carplay/catplay_carplay/src/video/pts.rs"]
pub mod pts;
#[path = "../../carplay/catplay_carplay/src/video/video_frame.rs"]
pub mod video_frame;
// ScreenFrame is an unused rustdoc import in video_frame.rs.
pub mod screen { pub struct ScreenFrame; }
pub mod video {
    pub use crate::{avcc::*,avcc_extended::*,nal::*,pts::*,video_frame::*};
}


// Include the real clock source (no network timing client/server).
#[path = "../../carplay/catplay_carplay/src/clock/media_clock.rs"]
pub mod media_clock;
#[path = "../../carplay/catplay_carplay/src/clock/media_session.rs"]
pub mod media_session;
#[path = "../../carplay/catplay_carplay/src/clock/media_pll.rs"]
pub mod media_pll;
#[path = "../../carplay/catplay_carplay/src/clock/rtcp_timesync.rs"]
pub mod rtcp_timesync;
pub mod clock {
    pub use crate::{media_clock::*, media_session::*, media_pll::*, rtcp_timesync::*};
}
