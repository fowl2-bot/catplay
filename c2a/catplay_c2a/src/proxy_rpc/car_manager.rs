use catplay_bt::disconnect_peer;
use catplay_carplay::{
    carplay_rx::AirPlayReceiverHandleRef,
    carplay_tx::{
        AirPlayTransmitter, AirPlayTransmitterProxyRef, AirPlayTransmitterSessionError, ExclusiveAudioTransport, ExclusiveScreenTransport,
        TeardownGuard,
    },
    clock::{MediaClockBox, NtpU64},
    events::CommandPending,
    modes::{ChangeModesResponse, ResourceTransferPriority},
    msg::{
        Command, CommandHidSendReport, CommandRequestUI, CommandType, ControllerFeature, ExtendedFeature, HevcInfo, InfoMessageResponse,
        LimitedUIElement, OemIcon, experimental_features_enabled, negotiate_proxied_features_with,
    },
    rtsp_frame::{HttpStatus, RtspError, RtspResponse, RtspResult},
    screen::tx::ScreenTransmitProxy,
    video::Pts,
};
use catplay_plist::{PlistByteArray, Value};
use catplay_tracing::ainfo;
use catplay_util::{EventToken, LazyAsync, sleep, spawn};
use catplay_util::{event_select, filling_slot, filling_slot_value, futures_xordered::FuturesOrdered, mpsc, oneshot};
use futures::{FutureExt, future::BoxFuture};
use log::{debug, error, info, warn};
// only the tests build `Display`/`HidDevice` values themselves (the production paths reach them through `InfoMessageResponse`)
#[cfg(test)]
use catplay_carplay::msg::{Display, HidDevice};
use macaddr::MacAddr6;
use std::{
    collections::VecDeque,
    path::PathBuf,
    str::FromStr,
    time::{Duration, Instant},
};

use crate::{
    airplay::{Authority, AuthorityReader, DisplayPhase, Error as MirrorError},
    airplay_adapter::H264Capabilities,
    airplay_authenticated::AuthenticatedMirrorSocket,
    airplay_bridge::AuthenticatedMirrorBridge,
    airplay_owner_port::{AudioAnchorEvidence, AudioAnchorRequest, MirrorAudioAdmission, MirrorOwnerPort, MirrorOwnerRequest, SetupFence},
    audiov2::AudioProxyUtil,
    proxy_rpc::{
        AltScreenManager, ModesArbiter, TxAdapterOp, tx_adapter::{PhoneSession, OutputLease, TxAdapterAction}, car_to_iphone_command_task::CarToIphoneCommandTask, overlay_manager::OverlayManager,
    },
    split_screen::ProductionSplitBackend,
};

use super::audio_negotiation::filter_audio_sample_rates_observed;
use crate::ui::native_dashboard::controller::SessionAction;

/// 104x104 PNG CatPlay launcher/return-to-car icon.
///
/// CarPlay's legacy `oemIcon` data was forwarded from the head unit, but iOS 27
/// only renders the modern `oemIcons` entry and some head units send a small
/// icon that appears transparent. Supply our own branded icon in both forms.
const CATPLAY_OEM_ICON_PX: u32 = 104;
const CATPLAY_OEM_ICON_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x68, 0x00, 0x00, 0x00, 0x68,
    0x08, 0x03, 0x00, 0x00, 0x00, 0x2a, 0xc2, 0x45, 0x93, 0x00, 0x00, 0x00, 0xc0, 0x50, 0x4c, 0x54, 0x45, 0x10, 0x12, 0x13, 0x2f, 0x86, 0x47, 0xeb,
    0xcf, 0xa0, 0x2f, 0x86, 0x48, 0x2f, 0x86, 0x47, 0xf1, 0xec, 0xe0, 0x30, 0x86, 0x48, 0x2f, 0x86, 0x48, 0x0e, 0x11, 0x12, 0x2e, 0x86, 0x47, 0xef,
    0xea, 0xde, 0x2f, 0x86, 0x48, 0x2e, 0x85, 0x47, 0x34, 0x30, 0x29, 0x0d, 0x10, 0x11, 0x0f, 0x10, 0x12, 0x0f, 0x11, 0x12, 0x0e, 0x11, 0x11, 0x0e,
    0x11, 0x12, 0x15, 0x1a, 0x17, 0xeb, 0xcf, 0xa1, 0x6d, 0x51, 0x36, 0xdf, 0xce, 0xae, 0xe0, 0xde, 0xd2, 0x9b, 0x90, 0x7b, 0xa5, 0xaa, 0x8e, 0x45,
    0x3d, 0x31, 0x41, 0x42, 0x40, 0x1f, 0x3a, 0x28, 0x23, 0x5c, 0x33, 0xc4, 0xaf, 0x8a, 0xde, 0xc5, 0x99, 0x6c, 0x66, 0x57, 0x71, 0x71, 0x6b, 0xb9,
    0xb8, 0xae, 0xbb, 0xc8, 0xb4, 0x2f, 0x54, 0x32, 0x2f, 0x86, 0x48, 0x2e, 0x33, 0x28, 0x2e, 0x84, 0x46, 0x39, 0x3a, 0x35, 0x38, 0x52, 0x3f, 0x27,
    0x6a, 0x3b, 0x2b, 0x82, 0x44, 0x2f, 0x87, 0x49, 0x3e, 0x90, 0x54, 0x0c, 0x0e, 0x0f, 0x0d, 0x0f, 0x10, 0x50, 0x53, 0x4f, 0x58, 0x61, 0x5c, 0x8b,
    0x85, 0x78, 0x8c, 0xa4, 0x8a, 0x72, 0x56, 0x39, 0xad, 0x75, 0x15, 0xec, 0xd6, 0xae, 0xee, 0xe8, 0xdc, 0x64, 0x4a, 0x31, 0x67, 0x50, 0x3a, 0x20,
    0x1d, 0x18, 0x23, 0x24, 0x24, 0x66, 0x93, 0x6c, 0x71, 0xa8, 0x7b, 0x0f, 0x12, 0x12, 0x0f, 0x12, 0x13, 0xd9, 0xe5, 0x25, 0xad, 0x00, 0x00, 0x0e,
    0x85, 0x49, 0x44, 0x41, 0x54, 0x78, 0xda, 0xa5, 0x5a, 0x0d, 0x93, 0xa2, 0x3c, 0x12, 0x0e, 0x52, 0x50, 0x48, 0x69, 0x36, 0x14, 0xee, 0x89, 0x32,
    0x7e, 0x52, 0xe5, 0x50, 0x8e, 0xae, 0x88, 0x3b, 0xe7, 0xac, 0xcc, 0x98, 0xff, 0xff, 0xaf, 0xae, 0xbb, 0x93, 0x40, 0xf8, 0x98, 0xbd, 0x7b, 0xeb,
    0x58, 0x47, 0x85, 0xc5, 0x3c, 0x74, 0xe7, 0xe9, 0xcf, 0x84, 0x09, 0x11, 0x04, 0xf0, 0xa2, 0x37, 0x7c, 0xe1, 0x39, 0xbe, 0xc3, 0xa7, 0xa0, 0x4f,
    0x49, 0xdf, 0x9f, 0x74, 0x41, 0x1f, 0xfa, 0x8b, 0x0c, 0xe8, 0xa6, 0xa0, 0xbe, 0xc9, 0xfc, 0x67, 0x60, 0xfe, 0x99, 0x83, 0x07, 0x01, 0x0b, 0xac,
    0x43, 0x01, 0x2a, 0x2c, 0x3a, 0x35, 0xa3, 0xe0, 0x07, 0x61, 0x35, 0x60, 0xf6, 0xa0, 0xad, 0xd3, 0xfa, 0xe7, 0xad, 0x23, 0x62, 0xbd, 0x4b, 0xe6,
    0x49, 0xf4, 0xcf, 0xd4, 0x40, 0x5a, 0xb6, 0xc0, 0xa0, 0xd5, 0x42, 0x6b, 0x04, 0x7d, 0x6e, 0x7e, 0xd3, 0x7e, 0x74, 0x3a, 0xd8, 0x20, 0x8e, 0x08,
    0x8c, 0xec, 0x6a, 0x0c, 0x4b, 0x0e, 0x52, 0xd2, 0xb3, 0x75, 0x49, 0xdf, 0xde, 0x68, 0x4d, 0x23, 0xb4, 0x24, 0x63, 0x3d, 0x9c, 0xfa, 0x0e, 0x6b,
    0xbc, 0xa0, 0xad, 0x31, 0xa3, 0xa1, 0x96, 0xf2, 0x02, 0x94, 0x58, 0x18, 0x89, 0x3a, 0xea, 0x8b, 0x02, 0x26, 0x70, 0xa6, 0x6a, 0x18, 0x75, 0x9b,
    0x68, 0x26, 0xab, 0xd6, 0xba, 0x20, 0x60, 0x86, 0xaa, 0x93, 0xb2, 0x8d, 0x16, 0x48, 0x25, 0xe9, 0x33, 0x20, 0xf5, 0xca, 0xa0, 0xa5, 0x3e, 0xf1,
    0x8d, 0xea, 0x34, 0x1e, 0x3e, 0x1f, 0x8d, 0x18, 0xd4, 0xe4, 0xd3, 0x1f, 0x52, 0x06, 0x52, 0x4f, 0x8a, 0xb4, 0xf5, 0x29, 0xf1, 0xee, 0xa7, 0xba,
    0xaf, 0xaf, 0x24, 0x05, 0x24, 0xda, 0x44, 0x80, 0xf7, 0x67, 0x87, 0x4c, 0xf5, 0x97, 0x7a, 0x6c, 0xd4, 0xab, 0xd4, 0x0f, 0xa3, 0x70, 0xf0, 0x21,
    0xf0, 0x22, 0xfc, 0x38, 0x10, 0xb5, 0xd5, 0x98, 0xd9, 0x60, 0xb6, 0x1e, 0x1b, 0x16, 0xa8, 0x67, 0x17, 0xea, 0x41, 0xf1, 0x59, 0xe9, 0x79, 0xe9,
    0xe4, 0x89, 0xaf, 0xa7, 0x92, 0x80, 0xfe, 0xe8, 0x2e, 0x26, 0xcd, 0x8d, 0x35, 0x3f, 0xcc, 0x5c, 0xd4, 0xaa, 0x13, 0x41, 0x84, 0xa7, 0x51, 0x4d,
    0x6a, 0x7a, 0x5a, 0x02, 0x92, 0x06, 0x48, 0xaa, 0x91, 0xe0, 0x8d, 0x31, 0x7a, 0xa7, 0x33, 0xa1, 0x6e, 0xa0, 0x4b, 0x8c, 0xe9, 0x3b, 0x98, 0x90,
    0x86, 0x0e, 0xb6, 0x4d, 0x75, 0x54, 0xa7, 0xcd, 0xd2, 0xe0, 0xc0, 0xb3, 0x33, 0xf6, 0x83, 0x5f, 0xac, 0xe3, 0x07, 0xc3, 0x21, 0x19, 0x1d, 0x92,
    0x40, 0xf4, 0x89, 0x7a, 0x02, 0x90, 0x57, 0xd6, 0x72, 0xd8, 0x93, 0xc5, 0x2c, 0xbd, 0xd5, 0xfc, 0x97, 0xfa, 0x51, 0xe3, 0x97, 0xd5, 0xf1, 0xf8,
    0x76, 0x6a, 0x1d, 0x6f, 0x12, 0xe1, 0x7e, 0x5d, 0xda, 0x07, 0x9c, 0x73, 0x81, 0x48, 0xf5, 0x9c, 0xfd, 0x37, 0x3b, 0xd2, 0x6c, 0x42, 0x2d, 0xc4,
    0xab, 0x57, 0xc7, 0x75, 0xe1, 0xe5, 0xfa, 0x8e, 0xef, 0xba, 0x27, 0xfa, 0xee, 0x9c, 0x56, 0xfc, 0xc2, 0x2f, 0xdd, 0x83, 0xd3, 0x2b, 0x40, 0x51,
    0x25, 0x79, 0x90, 0xbf, 0x7b, 0x06, 0x6d, 0x45, 0x01, 0x29, 0xfe, 0x45, 0xc3, 0xf8, 0xce, 0xd8, 0x05, 0x1c, 0xf8, 0x0e, 0x27, 0xe3, 0xb1, 0x7b,
    0x7a, 0x69, 0x01, 0xb4, 0x40, 0x39, 0xa9, 0x12, 0xf5, 0xaf, 0x94, 0x54, 0x9b, 0x7f, 0xd4, 0x00, 0x09, 0x43, 0x6f, 0xa2, 0x03, 0xe0, 0xa0, 0x04,
    0x63, 0x18, 0xda, 0x75, 0x27, 0x28, 0x94, 0xef, 0x00, 0xd0, 0xd8, 0x71, 0x4f, 0xa7, 0x58, 0x3d, 0xbe, 0x25, 0x8c, 0x75, 0x3c, 0x99, 0x32, 0xe7,
    0x8e, 0x97, 0x19, 0xf2, 0xde, 0xca, 0x03, 0x20, 0x0e, 0x1c, 0x13, 0x07, 0x5e, 0x88, 0x07, 0xb2, 0xf9, 0x00, 0x03, 0x60, 0x47, 0x6e, 0xc4, 0x50,
    0x80, 0x5c, 0xe3, 0xea, 0x6b, 0x48, 0x8a, 0xa0, 0xeb, 0xc1, 0xad, 0x30, 0xc1, 0x6d, 0xf5, 0x49, 0x16, 0xbf, 0x8d, 0x61, 0x4c, 0x18, 0x1c, 0xdf,
    0x27, 0xa8, 0xc1, 0x09, 0x69, 0x0f, 0xfe, 0x5e, 0xec, 0x71, 0xfb, 0x73, 0x15, 0x28, 0x91, 0x82, 0x3e, 0x90, 0xb0, 0xa0, 0x8c, 0xc3, 0x61, 0x2f,
    0x24, 0x8e, 0xeb, 0x9f, 0x1c, 0x7c, 0x77, 0x94, 0x40, 0x70, 0x69, 0xec, 0xbf, 0xc6, 0x9c, 0x73, 0x6e, 0x4d, 0x0f, 0xef, 0x4c, 0x54, 0xcd, 0x06,
    0x1b, 0x4d, 0xcd, 0x51, 0x64, 0x33, 0x8e, 0xd8, 0x2d, 0xdf, 0x14, 0xc5, 0x5c, 0x4d, 0x02, 0xdf, 0x75, 0x90, 0x79, 0x88, 0x88, 0xa4, 0x33, 0x40,
    0xdc, 0xe8, 0x8f, 0xae, 0xa8, 0xcb, 0x28, 0xd2, 0x40, 0xf8, 0x13, 0xc3, 0xf4, 0x8e, 0x4f, 0x28, 0x8f, 0xe3, 0x20, 0x03, 0xc6, 0xbe, 0x26, 0xf8,
    0x78, 0x82, 0xd0, 0x2f, 0xbc, 0x9e, 0x1a, 0x3d, 0x59, 0x0a, 0xa5, 0x96, 0x8a, 0x33, 0x72, 0x57, 0xa4, 0x29, 0x6e, 0xa9, 0x4e, 0x74, 0x23, 0x11,
    0x72, 0x5b, 0x53, 0x01, 0x91, 0x94, 0x58, 0x8e, 0x8f, 0xb8, 0x13, 0xdf, 0x7d, 0x0d, 0x70, 0x58, 0xf6, 0x78, 0x08, 0x23, 0xd7, 0xc5, 0x48, 0xc7,
    0x79, 0xfc, 0xc0, 0xaf, 0x8c, 0xe9, 0x50, 0xd5, 0x91, 0x88, 0x2e, 0x71, 0x2b, 0x1e, 0x21, 0xb7, 0x49, 0x61, 0x48, 0x32, 0x54, 0xa0, 0x22, 0x36,
    0x70, 0x02, 0xb8, 0xbe, 0x22, 0x61, 0x1e, 0xd3, 0xe9, 0x14, 0xe7, 0x4a, 0x69, 0x4f, 0x23, 0xb1, 0xaa, 0xaa, 0x90, 0xfa, 0x02, 0x69, 0xd7, 0x3c,
    0xbe, 0x1e, 0xba, 0x91, 0x88, 0x07, 0x4d, 0xf0, 0x59, 0xe1, 0xf8, 0x24, 0x0d, 0xfe, 0x1b, 0x23, 0xd2, 0x04, 0xdf, 0x7c, 0xa7, 0x42, 0x2a, 0xb0,
    0xe9, 0x9f, 0x9f, 0xcb, 0xe9, 0x83, 0x37, 0x1c, 0x80, 0xaf, 0x71, 0x35, 0xfd, 0x58, 0x22, 0x10, 0x7a, 0xbc, 0x67, 0x2f, 0x41, 0x61, 0x96, 0x4d,
    0x19, 0xde, 0x09, 0xb6, 0x42, 0xd5, 0x8d, 0x5d, 0x25, 0x11, 0x42, 0xa1, 0x41, 0xe1, 0xd7, 0x37, 0xa2, 0x5c, 0x3c, 0xfd, 0xf9, 0x13, 0x91, 0x2e,
    0x66, 0x92, 0xe0, 0x0d, 0x84, 0xfc, 0xf8, 0xb9, 0xc4, 0x4b, 0x82, 0x35, 0x7a, 0x6b, 0x78, 0xc6, 0x44, 0x37, 0xb6, 0xa2, 0x4c, 0xab, 0x31, 0x8a,
    0xe0, 0x13, 0x88, 0xa3, 0x5e, 0x40, 0x75, 0x1f, 0x39, 0xc7, 0x49, 0x73, 0x3f, 0x15, 0x12, 0xaf, 0x29, 0xf1, 0xa8, 0xaa, 0x0f, 0xb8, 0xa4, 0x55,
    0x27, 0x2d, 0x3d, 0x35, 0x12, 0x45, 0x2d, 0x28, 0x8a, 0x6f, 0x2b, 0x25, 0x08, 0x72, 0xda, 0x71, 0xd4, 0x44, 0x11, 0x3b, 0xd0, 0x88, 0xe8, 0xe9,
    0x11, 0xe8, 0xa7, 0x9a, 0x27, 0x75, 0xa5, 0xaa, 0x96, 0x88, 0x1d, 0xa3, 0x17, 0xa7, 0x98, 0xde, 0xb5, 0xd8, 0x21, 0x7a, 0x07, 0x62, 0x85, 0x03,
    0x8f, 0x15, 0x1d, 0xd4, 0x07, 0xb1, 0xdd, 0x39, 0x06, 0x64, 0x33, 0x1a, 0xe8, 0x63, 0x3a, 0x7d, 0xe4, 0xcb, 0x74, 0x99, 0x57, 0x80, 0x03, 0xd3,
    0x06, 0xd0, 0x0c, 0x40, 0x75, 0xa4, 0x30, 0xa3, 0x45, 0x5d, 0x7a, 0x1b, 0x8e, 0x63, 0x8c, 0x58, 0xf9, 0x3e, 0x4d, 0x11, 0x79, 0x53, 0x45, 0x08,
    0x97, 0xac, 0x89, 0xb8, 0x60, 0x80, 0x40, 0xa4, 0x64, 0x34, 0x9a, 0x8d, 0x46, 0xff, 0x5e, 0x97, 0x4b, 0x14, 0xe8, 0x67, 0xc5, 0x40, 0x3e, 0x88,
    0x4a, 0x4f, 0x4b, 0x22, 0xd1, 0x31, 0x58, 0x6e, 0x09, 0xa4, 0x55, 0x87, 0xb6, 0xea, 0xbf, 0x9e, 0x6f, 0xfb, 0x2c, 0x5b, 0x7c, 0x9d, 0xc9, 0x01,
    0xbd, 0x31, 0xa4, 0xb7, 0x06, 0xda, 0x26, 0xeb, 0xd1, 0xcc, 0x1c, 0xeb, 0xdf, 0x20, 0x62, 0x85, 0x44, 0x7f, 0xb2, 0x81, 0x54, 0xa8, 0xab, 0x3a,
    0xca, 0xca, 0x04, 0xaa, 0x8e, 0xa6, 0xc6, 0x19, 0x7f, 0xcd, 0x3d, 0xcf, 0x0b, 0xe1, 0xcf, 0xcb, 0x3e, 0x41, 0x2c, 0xe7, 0x48, 0x12, 0x55, 0x30,
    0xea, 0xef, 0x35, 0xc8, 0x02, 0xf2, 0x18, 0xa4, 0xcd, 0x6f, 0x20, 0x1d, 0x4e, 0x18, 0xc5, 0xd9, 0x16, 0x10, 0xb7, 0x81, 0x78, 0x43, 0x0a, 0x02,
    0x22, 0xd6, 0xf9, 0x99, 0xe7, 0xcd, 0x6f, 0x9f, 0x9f, 0x9f, 0x5f, 0x0b, 0x00, 0xbc, 0xbd, 0xc2, 0x15, 0x70, 0x41, 0x3c, 0x06, 0x86, 0xfd, 0x5e,
    0x23, 0x0c, 0xe1, 0x8c, 0x0c, 0x12, 0xd0, 0x10, 0x9d, 0x9d, 0x76, 0xdf, 0xc2, 0xd2, 0x14, 0xff, 0x26, 0x25, 0x5e, 0x29, 0x13, 0x02, 0x9c, 0xf9,
    0xe7, 0xab, 0xab, 0x02, 0xec, 0xed, 0xee, 0x2d, 0x26, 0x44, 0xbc, 0x0b, 0x9b, 0x2e, 0x41, 0x9e, 0xd9, 0x48, 0x89, 0x44, 0x07, 0x69, 0x0f, 0xa6,
    0x08, 0xed, 0x68, 0x30, 0x4e, 0x30, 0xf0, 0x5d, 0xf8, 0x6a, 0xd7, 0x2d, 0x47, 0x8a, 0xdb, 0x6e, 0xe6, 0x65, 0x67, 0x0a, 0xe5, 0x64, 0xbb, 0x9f,
    0x73, 0xef, 0x0b, 0x24, 0x85, 0x69, 0xfa, 0x55, 0x4d, 0xd7, 0x06, 0x63, 0x46, 0x20, 0x4a, 0xba, 0x2d, 0xb9, 0xd7, 0x40, 0xa7, 0xcc, 0x8d, 0xc9,
    0x46, 0x8d, 0x44, 0x35, 0x19, 0x49, 0x66, 0x76, 0xa4, 0x00, 0xf4, 0xe9, 0xcd, 0x01, 0x07, 0x51, 0xc6, 0x63, 0xb4, 0xd6, 0x4f, 0xef, 0x8e, 0x94,
    0x00, 0x77, 0xf7, 0xf8, 0x33, 0xd3, 0xa2, 0xe8, 0x77, 0x54, 0xdf, 0x68, 0xb4, 0x26, 0x47, 0x21, 0x65, 0x4b, 0x77, 0x7a, 0x74, 0x0a, 0x7c, 0x3f,
    0x6c, 0xcd, 0x61, 0xce, 0x7e, 0x44, 0x4a, 0xbf, 0x66, 0xe1, 0x17, 0xf2, 0xe1, 0x3c, 0x01, 0x91, 0x7c, 0xcc, 0x83, 0x16, 0xde, 0x1e, 0x04, 0x3c,
    0xbd, 0x70, 0x81, 0x44, 0x98, 0x8d, 0xd6, 0xc9, 0x5a, 0x4d, 0x11, 0xbc, 0x36, 0x65, 0xb2, 0x99, 0x1d, 0x38, 0x79, 0x06, 0x2a, 0x06, 0x3b, 0xa5,
    0x0b, 0x1b, 0xb2, 0x57, 0x71, 0x44, 0xc5, 0x81, 0x40, 0xaf, 0xe8, 0xde, 0x80, 0x6f, 0x27, 0x9a, 0xa5, 0xc9, 0x39, 0x0c, 0xcf, 0xee, 0x18, 0xb2,
    0x93, 0x82, 0x04, 0xd9, 0xe6, 0x15, 0xab, 0xd4, 0x5c, 0xcd, 0x92, 0xf8, 0x71, 0xd8, 0xce, 0xb6, 0x5c, 0xe5, 0x77, 0x96, 0x0f, 0xfa, 0x3e, 0xdd,
    0x42, 0x17, 0x84, 0xaa, 0x1b, 0xdf, 0xbc, 0x1b, 0x78, 0x05, 0x00, 0x02, 0x6a, 0x9f, 0xc7, 0x94, 0x6c, 0x65, 0x30, 0x4b, 0x90, 0x9d, 0x5c, 0x16,
    0xa4, 0xb0, 0x24, 0xad, 0xc4, 0xa1, 0xda, 0xa0, 0xea, 0x36, 0xb1, 0x38, 0x14, 0xbb, 0x59, 0x42, 0x12, 0xa9, 0xc0, 0xd7, 0x4e, 0x20, 0x45, 0xcf,
    0x33, 0x10, 0xd2, 0x11, 0x87, 0xc5, 0x51, 0x21, 0xf4, 0x21, 0x90, 0xe7, 0x2d, 0xce, 0xe8, 0x1b, 0x00, 0x1b, 0xb2, 0x13, 0x3e, 0xd5, 0x54, 0x5b,
    0xc6, 0x51, 0x91, 0x26, 0x48, 0xb8, 0xe4, 0x21, 0xd2, 0x7c, 0x33, 0x5a, 0x0b, 0x4a, 0x23, 0x9f, 0x1a, 0xc9, 0x54, 0xe0, 0x0d, 0x50, 0x2b, 0x07,
    0x22, 0x89, 0x7c, 0x7c, 0xfc, 0x33, 0xc6, 0x0a, 0x05, 0x04, 0x56, 0x04, 0xe0, 0x5f, 0xde, 0xc2, 0x7d, 0x93, 0x7c, 0xab, 0x70, 0x46, 0x9b, 0x22,
    0xce, 0xab, 0x64, 0xa4, 0x98, 0x5d, 0x80, 0x68, 0x1b, 0x24, 0x03, 0xa8, 0xae, 0xa1, 0x82, 0xb0, 0x22, 0xac, 0xc1, 0x11, 0xf5, 0x4b, 0x1e, 0x31,
    0xe9, 0x01, 0x20, 0xdf, 0x75, 0x0d, 0xd0, 0xfc, 0x13, 0x1c, 0x1e, 0x00, 0x39, 0x10, 0x29, 0x92, 0x51, 0x7d, 0xac, 0x37, 0x8a, 0xe0, 0xff, 0x56,
    0xef, 0xbf, 0xb8, 0xf6, 0xde, 0xa2, 0xa5, 0x39, 0x61, 0xe6, 0xc8, 0xba, 0x8c, 0x9e, 0x97, 0x1d, 0x91, 0xd4, 0xa8, 0x3a, 0x5f, 0x03, 0xdd, 0x17,
    0x67, 0xcc, 0x4f, 0x40, 0x75, 0x93, 0x8a, 0xc7, 0x9b, 0x51, 0xfb, 0x58, 0xaf, 0xd7, 0x1b, 0x45, 0xbd, 0x0b, 0xe8, 0x0e, 0x02, 0xac, 0x90, 0xdd,
    0x22, 0xd6, 0x00, 0xd9, 0x69, 0x39, 0x01, 0x81, 0x5b, 0xbb, 0x81, 0x9e, 0x7c, 0x43, 0x06, 0xca, 0x50, 0x4e, 0x80, 0x0d, 0xce, 0x8e, 0x95, 0xf0,
    0xf8, 0x49, 0x3c, 0x4d, 0xb7, 0x09, 0x71, 0x2e, 0x8d, 0xe3, 0xb8, 0x84, 0x79, 0x2a, 0xf2, 0x3c, 0x8e, 0xc5, 0x05, 0x2b, 0x24, 0xd9, 0x23, 0x33,
    0x6b, 0xe7, 0x93, 0x0a, 0x15, 0x59, 0xe7, 0x23, 0xbd, 0x7d, 0x4d, 0x6f, 0x8a, 0xeb, 0xae, 0x7f, 0x06, 0x8b, 0x7d, 0xc1, 0x88, 0xb4, 0xc5, 0xd8,
    0x30, 0x5b, 0x27, 0xbb, 0x14, 0x3d, 0xc4, 0xfa, 0xc1, 0xa6, 0xa0, 0x41, 0x90, 0x6a, 0x77, 0xd1, 0x81, 0x6f, 0xfa, 0xec, 0x94, 0x96, 0x01, 0x8b,
    0xa2, 0x5e, 0xd4, 0x25, 0xd5, 0x81, 0x37, 0xc8, 0xbc, 0x1b, 0xe6, 0xdb, 0xe7, 0x57, 0x57, 0xc5, 0x25, 0x34, 0xd8, 0xd3, 0x11, 0x7c, 0x1d, 0x5f,
    0x2a, 0xe5, 0xad, 0x93, 0x24, 0x41, 0x9d, 0xad, 0xf3, 0xcd, 0x6c, 0xb4, 0x59, 0xfe, 0xd9, 0x4e, 0xd1, 0xd7, 0x81, 0x38, 0x8f, 0x8f, 0xce, 0x24,
    0xf5, 0x12, 0x48, 0x55, 0xcd, 0xa3, 0x44, 0x70, 0x80, 0x00, 0x9f, 0x2e, 0x65, 0x78, 0x3e, 0x7d, 0x7c, 0xa1, 0x4b, 0xc2, 0xb4, 0x81, 0x70, 0xd6,
    0x69, 0x95, 0x6e, 0xb7, 0x79, 0x02, 0xc2, 0x95, 0x00, 0x34, 0xdb, 0xee, 0x16, 0x69, 0x8c, 0x5e, 0x15, 0x98, 0xfc, 0xfe, 0x68, 0x9a, 0x08, 0x43,
    0x40, 0x91, 0xc9, 0xec, 0x50, 0x75, 0x8e, 0x73, 0xba, 0x21, 0xd7, 0x4e, 0x2a, 0x2b, 0x76, 0x4e, 0x9f, 0x77, 0x34, 0x57, 0xf0, 0xde, 0x87, 0x8d,
    0x62, 0x00, 0x86, 0x86, 0xb2, 0x5a, 0x6e, 0xd3, 0xf8, 0x50, 0x2d, 0x0f, 0x79, 0x92, 0xc4, 0xe8, 0xeb, 0x7e, 0xc5, 0x72, 0xfa, 0x5e, 0x13, 0x5c,
    0xe5, 0xab, 0x7c, 0xb8, 0xcf, 0xf0, 0x14, 0x47, 0x15, 0x19, 0x60, 0xf2, 0xef, 0x5f, 0x24, 0xd2, 0x69, 0x7c, 0xc2, 0x30, 0x41, 0x2e, 0x35, 0x5e,
    0xd7, 0x74, 0x4b, 0xae, 0xd7, 0x22, 0x5f, 0x16, 0xbb, 0xb2, 0x48, 0x8b, 0xeb, 0xf5, 0x9a, 0x3f, 0xc1, 0x33, 0xfc, 0x78, 0x8f, 0xdf, 0x3f, 0x98,
    0xdd, 0xdd, 0x8a, 0x34, 0xeb, 0xb8, 0x35, 0x49, 0xa2, 0x26, 0x03, 0x16, 0x77, 0x38, 0x2b, 0xde, 0x7c, 0xf1, 0x05, 0x81, 0x6f, 0x3f, 0xf7, 0xee,
    0xb7, 0x89, 0x7b, 0x7a, 0x8d, 0xd9, 0x62, 0x66, 0x70, 0x76, 0xd7, 0xa2, 0xd8, 0x50, 0x90, 0x00, 0x8b, 0x8d, 0xab, 0xe2, 0x5a, 0xc0, 0x04, 0x3e,
    0xdf, 0xdf, 0xdf, 0x1f, 0xad, 0x12, 0x89, 0xf2, 0x13, 0xab, 0x2a, 0xb7, 0x42, 0xc5, 0xd1, 0x31, 0xb5, 0xe4, 0x67, 0xa6, 0x1d, 0x43, 0xb8, 0x3f,
    0x3b, 0x24, 0x50, 0x61, 0x70, 0x66, 0xbb, 0x6b, 0xb9, 0x5e, 0x2e, 0x93, 0xd1, 0x66, 0xb6, 0xde, 0x32, 0x0c, 0xf1, 0x87, 0x6b, 0x01, 0x59, 0xc3,
    0xfb, 0xf4, 0x9d, 0xfd, 0xdd, 0xa9, 0xf2, 0xc8, 0x18, 0xd2, 0xd1, 0xa1, 0xba, 0x8b, 0xa2, 0xd2, 0xf9, 0x6b, 0x01, 0xc7, 0xd7, 0xf9, 0x34, 0xc6,
    0x18, 0xf8, 0xc2, 0x1f, 0xda, 0x5c, 0x67, 0xc9, 0x75, 0x07, 0xd2, 0x94, 0x87, 0x1f, 0x94, 0xfb, 0x50, 0x1e, 0x56, 0x15, 0x29, 0xe4, 0xff, 0x92,
    0xc9, 0xda, 0xd9, 0xf5, 0x73, 0x86, 0xba, 0xf5, 0x45, 0x40, 0x68, 0x38, 0x94, 0x40, 0x3a, 0x44, 0x6c, 0xa4, 0x1d, 0xe5, 0x2a, 0xee, 0x5b, 0xcc,
    0x4b, 0xed, 0xe8, 0xae, 0x57, 0x82, 0x04, 0x42, 0x70, 0x0d, 0x74, 0xb9, 0xe4, 0x79, 0x15, 0x33, 0x19, 0xff, 0xfe, 0x60, 0x6d, 0x7f, 0x33, 0x18,
    0x8f, 0x50, 0x75, 0x3e, 0x55, 0x5d, 0x54, 0x19, 0x11, 0x10, 0x82, 0x52, 0xb1, 0x04, 0x69, 0x50, 0xa5, 0x80, 0x16, 0xd7, 0x52, 0xc7, 0xf2, 0x52,
    0x97, 0x2f, 0xa8, 0xbc, 0xf4, 0x5a, 0x30, 0xf6, 0xf1, 0x1e, 0xcb, 0x7e, 0x77, 0x8b, 0xdb, 0x54, 0xd0, 0x0d, 0xa6, 0xa3, 0x4a, 0x1c, 0x7d, 0x93,
    0x77, 0x3b, 0x2a, 0x87, 0xc0, 0xea, 0x12, 0x94, 0xa7, 0x7c, 0x6a, 0x79, 0x5d, 0xeb, 0x30, 0x5e, 0xea, 0x2a, 0x0c, 0xb2, 0x7f, 0xe2, 0x1e, 0x38,
    0x86, 0x47, 0xaf, 0x63, 0xc7, 0xda, 0x39, 0xbf, 0x72, 0xab, 0x6c, 0xe5, 0xea, 0xd1, 0x7d, 0x93, 0x75, 0x4f, 0x54, 0xa9, 0x89, 0x81, 0x50, 0xe6,
    0x2a, 0xbe, 0x6e, 0x67, 0x2a, 0xab, 0x1b, 0x6d, 0xeb, 0x2e, 0x00, 0xbb, 0xe2, 0x11, 0x8b, 0x6e, 0x1a, 0xa4, 0xed, 0x88, 0xb7, 0x1c, 0x10, 0x25,
    0x90, 0xbe, 0xaa, 0xc2, 0x1c, 0x5d, 0xf3, 0xc1, 0xe7, 0x04, 0x51, 0x7d, 0x4c, 0x89, 0x5e, 0x82, 0x84, 0xa6, 0xa8, 0x24, 0x5e, 0x83, 0x03, 0xda,
    0x36, 0x75, 0x52, 0x8e, 0x40, 0xe9, 0x40, 0xff, 0x96, 0x33, 0x8d, 0xc8, 0xed, 0x56, 0x10, 0xe4, 0xde, 0x30, 0x45, 0x13, 0x47, 0x33, 0x0f, 0xe1,
    0x7c, 0x2a, 0xcb, 0xb1, 0x24, 0x7b, 0x95, 0x97, 0x35, 0x4d, 0x91, 0xca, 0xbb, 0x67, 0xa3, 0x43, 0xde, 0x94, 0xe4, 0xa4, 0x3b, 0x10, 0xa9, 0x29,
    0x90, 0xa2, 0x56, 0x7d, 0x24, 0x3a, 0xa1, 0xfc, 0x45, 0x79, 0x51, 0x95, 0x46, 0x3a, 0xfa, 0x50, 0x57, 0xc0, 0x92, 0xb6, 0xca, 0x58, 0x37, 0x2a,
    0x7f, 0x4c, 0x7e, 0xd8, 0x8d, 0x06, 0x12, 0xa9, 0xea, 0x88, 0x14, 0xb5, 0x32, 0x55, 0x45, 0xc6, 0x27, 0xf6, 0xd1, 0x9e, 0x2f, 0xaa, 0x1d, 0xa3,
    0x8a, 0xa4, 0x13, 0x81, 0x00, 0x8c, 0xa2, 0x5f, 0x45, 0xe9, 0x48, 0x72, 0x55, 0x2c, 0xdf, 0x8c, 0x96, 0xad, 0x46, 0x4d, 0x0c, 0x9a, 0xdb, 0x15,
    0x52, 0xb6, 0xbc, 0x77, 0xd4, 0xf2, 0x75, 0x56, 0xe3, 0x59, 0xb2, 0x37, 0xd5, 0x58, 0x20, 0xca, 0x61, 0x97, 0x01, 0x4b, 0x5a, 0xf4, 0xb3, 0x8e,
    0x7f, 0x44, 0xd2, 0xcd, 0x16, 0x68, 0x44, 0x28, 0xd1, 0x9f, 0xa4, 0xdd, 0x0f, 0xe2, 0x55, 0xbe, 0xff, 0xd7, 0x02, 0x25, 0x8a, 0xda, 0xc9, 0x08,
    0xeb, 0xb4, 0x38, 0x14, 0x12, 0x5b, 0xf9, 0x13, 0x2a, 0xf6, 0xd0, 0x78, 0xe0, 0xab, 0x62, 0x39, 0xf5, 0xd2, 0x5e, 0x72, 0x08, 0xdc, 0xe5, 0x75,
    0x4b, 0xb5, 0xc4, 0x28, 0xb9, 0x54, 0xdd, 0x7e, 0x4d, 0xbc, 0xdf, 0x6c, 0x8a, 0x01, 0x17, 0x24, 0xec, 0x85, 0x09, 0xdd, 0x67, 0x10, 0xac, 0xc2,
    0x94, 0x11, 0x09, 0x07, 0x8a, 0x53, 0x42, 0xf9, 0x04, 0xe4, 0x9e, 0xe2, 0x14, 0x67, 0xa1, 0x54, 0x4e, 0x61, 0x11, 0xb7, 0xdb, 0x33, 0x98, 0x3f,
    0xca, 0xdd, 0x7a, 0x1b, 0xf7, 0x3b, 0x76, 0x96, 0x1d, 0x35, 0x8d, 0x7f, 0xc1, 0xb4, 0x25, 0x29, 0x10, 0x87, 0x0a, 0xcb, 0xf1, 0x18, 0xa9, 0x0e,
    0x12, 0x95, 0xe5, 0x42, 0xbb, 0xbb, 0x92, 0x71, 0xbb, 0x69, 0x47, 0x8e, 0x48, 0xb2, 0x18, 0x5d, 0x5d, 0xd7, 0x55, 0xeb, 0xa6, 0x93, 0xb0, 0x9d,
    0x1d, 0xd6, 0x96, 0x2c, 0x3e, 0x9a, 0x5e, 0xd3, 0x44, 0x37, 0x36, 0x54, 0xfd, 0x0c, 0x81, 0x6f, 0xad, 0x33, 0xfb, 0x75, 0xc1, 0x0d, 0x40, 0xd3,
    0xae, 0x09, 0xb0, 0xc3, 0xaa, 0x2b, 0x4b, 0x61, 0x5b, 0x27, 0xeb, 0x27, 0xde, 0xaa, 0xef, 0x1c, 0x1f, 0x4f, 0xda, 0x3d, 0x8c, 0xb1, 0x61, 0x07,
    0xe2, 0xf8, 0x54, 0xce, 0xba, 0xab, 0x42, 0xd1, 0x6d, 0xab, 0x2a, 0xf4, 0x0b, 0xb7, 0xda, 0x40, 0xd4, 0x44, 0x93, 0x4d, 0x4b, 0x55, 0x74, 0x52,
    0x62, 0xdb, 0x8c, 0xd4, 0x22, 0x07, 0xca, 0xb4, 0xd2, 0x4d, 0x0c, 0x34, 0x5c, 0x6c, 0x03, 0xd1, 0x54, 0x8d, 0xdd, 0x53, 0x05, 0xf6, 0x9a, 0xfc,
    0x89, 0x75, 0xfb, 0x8c, 0x1b, 0xd6, 0xa1, 0x54, 0x42, 0xb5, 0x54, 0x4d, 0xcb, 0xd4, 0xd2, 0x1d, 0x2e, 0xeb, 0x08, 0xd1, 0x32, 0x25, 0x61, 0x5a,
    0xd9, 0x00, 0xf5, 0x76, 0x32, 0x19, 0x83, 0xea, 0x9f, 0x10, 0xe1, 0x8f, 0xd3, 0xfc, 0xa1, 0x3a, 0x67, 0xfc, 0x62, 0x43, 0xf1, 0xa7, 0xee, 0x7d,
    0x4b, 0x51, 0x33, 0x2b, 0xe8, 0x76, 0x4e, 0x44, 0x60, 0xb7, 0xf0, 0xd1, 0x92, 0xe8, 0x10, 0xd5, 0xcb, 0xcb, 0xaa, 0x77, 0xc4, 0x78, 0x7b, 0x64,
    0x28, 0x14, 0x71, 0xfa, 0xa7, 0x7e, 0x62, 0xfa, 0xf9, 0xfd, 0x6a, 0x95, 0x35, 0xe4, 0x8e, 0x94, 0xea, 0x54, 0x2f, 0x9a, 0xfd, 0x83, 0xc3, 0xea,
    0xb0, 0x33, 0x61, 0x75, 0xeb, 0xec, 0x7c, 0x4b, 0xb0, 0xb6, 0x8c, 0x6a, 0xbd, 0x40, 0x63, 0x49, 0xf6, 0xbf, 0x03, 0xaa, 0x25, 0x03, 0x26, 0x54,
    0x87, 0x3d, 0x10, 0xa2, 0xd7, 0xf7, 0x1e, 0xea, 0x9c, 0x08, 0x4a, 0x9f, 0xbf, 0x7b, 0xee, 0xbf, 0x49, 0xa4, 0x96, 0x41, 0x64, 0xb3, 0x08, 0x15,
    0xf4, 0xd6, 0x26, 0x2c, 0x73, 0x55, 0xcb, 0x2a, 0x8c, 0x55, 0x69, 0x5a, 0x0d, 0x8c, 0x2b, 0x54, 0x8f, 0x16, 0x8f, 0x14, 0x72, 0xd3, 0x06, 0x4a,
    0x51, 0x48, 0xc8, 0xa7, 0xcd, 0xef, 0xda, 0x60, 0xc9, 0xb6, 0xea, 0x8e, 0xb8, 0x59, 0x76, 0x82, 0x1f, 0xa4, 0x94, 0x68, 0xed, 0x0f, 0x36, 0x46,
    0x8e, 0xc8, 0x85, 0xaa, 0x97, 0x92, 0x8a, 0x5d, 0x3c, 0x2f, 0xed, 0x48, 0x25, 0xb5, 0x1d, 0x89, 0xa1, 0x6a, 0xc2, 0x5a, 0xb2, 0xd0, 0x4b, 0x50,
    0x20, 0x4f, 0x3a, 0x87, 0xc1, 0xf0, 0x2f, 0xb7, 0x80, 0xb2, 0xb0, 0x44, 0xa0, 0xf0, 0x1e, 0x86, 0xa1, 0xb7, 0xaf, 0x2c, 0x20, 0xbd, 0xea, 0xa2,
    0x60, 0x74, 0x77, 0xab, 0xb3, 0x08, 0x22, 0x7a, 0x39, 0x10, 0x39, 0x86, 0xb9, 0x37, 0x87, 0x7c, 0xa6, 0x98, 0x7b, 0x19, 0x0d, 0xf3, 0xcb, 0x06,
    0xf2, 0xf2, 0x38, 0xdf, 0x79, 0x5e, 0x62, 0x80, 0xb8, 0x35, 0x5f, 0x42, 0x9b, 0x91, 0x49, 0x86, 0xf9, 0x10, 0x19, 0xcc, 0xfa, 0x24, 0xdc, 0xbb,
    0x0d, 0xd5, 0x18, 0xc5, 0xfd, 0x9e, 0xb2, 0xc3, 0x02, 0x60, 0xcb, 0x38, 0xcf, 0xee, 0xde, 0x3c, 0x2b, 0x8a, 0xd0, 0x43, 0x29, 0xf7, 0x61, 0x16,
    0x21, 0x50, 0xbc, 0xcb, 0x20, 0x6d, 0x3e, 0xb0, 0x7d, 0xb6, 0x85, 0xab, 0xbb, 0x6c, 0x2f, 0x64, 0xc7, 0x56, 0x83, 0xa8, 0x9b, 0x40, 0xd6, 0x2b,
    0x7a, 0x52, 0x2e, 0x40, 0x12, 0x5a, 0xe7, 0x7a, 0xc4, 0x71, 0x35, 0x0f, 0xe7, 0x59, 0xe8, 0x2d, 0x52, 0x9a, 0x9c, 0x9d, 0x06, 0x5a, 0x84, 0x99,
    0x00, 0x20, 0xb9, 0x0f, 0xef, 0x19, 0xdc, 0x50, 0xdd, 0xbc, 0x3d, 0xc2, 0x7b, 0x25, 0x13, 0x5d, 0x72, 0xab, 0x50, 0x6e, 0xaf, 0x68, 0x93, 0xa5,
    0xe1, 0xaa, 0xa4, 0x80, 0x22, 0x4c, 0xaf, 0xa5, 0x81, 0x54, 0xfb, 0x45, 0xcc, 0x60, 0xf8, 0x98, 0x65, 0x9e, 0x56, 0x1d, 0x63, 0x87, 0x79, 0xb8,
    0x40, 0xd5, 0x55, 0xfb, 0x0c, 0xd2, 0xe0, 0x79, 0x08, 0xf8, 0xe1, 0x83, 0xe5, 0x08, 0x3d, 0xb4, 0x84, 0xad, 0xd6, 0xf8, 0xac, 0x2a, 0x3d, 0xd0,
    0x6b, 0x06, 0x59, 0x78, 0xc3, 0xb6, 0xb2, 0xe1, 0x53, 0x9e, 0xe6, 0x5e, 0x98, 0xd6, 0x40, 0x59, 0x06, 0x42, 0xdc, 0x53, 0x3d, 0x47, 0x60, 0x06,
    0x59, 0x98, 0xb0, 0xb9, 0x77, 0x65, 0xa5, 0x97, 0x09, 0xd9, 0x5b, 0x69, 0xb1, 0xc2, 0x84, 0xb0, 0x6b, 0x73, 0xe4, 0xcc, 0x1e, 0x15, 0xa1, 0x39,
    0x1b, 0xdf, 0xee, 0x77, 0x2f, 0xb4, 0x81, 0xf0, 0x0c, 0x04, 0x21, 0xa0, 0xeb, 0xbf, 0x3c, 0xe0, 0x20, 0x3c, 0x57, 0xe9, 0x2d, 0x60, 0xe2, 0x4a,
    0x56, 0x67, 0xc3, 0x91, 0xf8, 0x2f, 0x4b, 0x6f, 0xd8, 0xf9, 0x2e, 0xbd, 0x79, 0x85, 0x48, 0xf1, 0xed, 0x36, 0x85, 0xef, 0xbb, 0x22, 0xf5, 0xee,
    0x0d, 0x50, 0xb9, 0xdb, 0xa2, 0x28, 0x08, 0x94, 0x86, 0x5e, 0x79, 0x4d, 0xf7, 0xe1, 0x4d, 0xe6, 0xf0, 0x13, 0xcf, 0x3b, 0xc8, 0x1e, 0xb3, 0x87,
    0x9a, 0xb7, 0xf5, 0x32, 0x48, 0x0e, 0x93, 0x8f, 0x56, 0x7f, 0x0b, 0xe7, 0x8f, 0xcc, 0xdb, 0x81, 0xfd, 0x92, 0x44, 0xa0, 0x21, 0x04, 0x9a, 0x2a,
    0x1b, 0x45, 0xa0, 0x32, 0x04, 0xfe, 0xc7, 0x73, 0xfc, 0x8f, 0x2c, 0x84, 0x6a, 0x9a, 0x0d, 0xce, 0xd0, 0x40, 0x4f, 0x55, 0xf3, 0x0e, 0x44, 0x02,
    0xe3, 0x2f, 0x81, 0x6c, 0x3b, 0x24, 0x72, 0x7a, 0xc5, 0x39, 0x01, 0x86, 0xcd, 0xcb, 0xb4, 0xa0, 0xc7, 0x26, 0xe3, 0x02, 0xa0, 0x5d, 0x78, 0x47,
    0x81, 0x10, 0x68, 0x07, 0x1a, 0xdc, 0x0d, 0x6f, 0x67, 0x18, 0x00, 0xaa, 0x85, 0x2a, 0xc1, 0xfc, 0x01, 0xec, 0xaa, 0x9c, 0x44, 0x58, 0xa2, 0x44,
    0xd7, 0xbb, 0xa2, 0xf7, 0x41, 0x11, 0x12, 0x81, 0x2a, 0xfc, 0xcf, 0x3d, 0x91, 0xb4, 0xba, 0x03, 0xcb, 0xb5, 0x33, 0xe3, 0x7d, 0x20, 0xd1, 0x62,
    0x87, 0x68, 0x3a, 0x4f, 0xd5, 0xb5, 0x2c, 0xaf, 0x0f, 0x7c, 0xf2, 0x6a, 0xb7, 0xcb, 0x45, 0x9a, 0x43, 0x29, 0x77, 0xd8, 0xee, 0xa6, 0x0f, 0x74,
    0xa5, 0x24, 0x92, 0xc0, 0x6f, 0xf1, 0x75, 0x57, 0x00, 0x2b, 0x0f, 0xca, 0x71, 0x48, 0x19, 0xf4, 0xa7, 0xc8, 0x96, 0x48, 0xd8, 0xc1, 0x5c, 0xfb,
    0x56, 0xf2, 0x28, 0xcc, 0x44, 0x41, 0xb5, 0x6e, 0xcd, 0x4c, 0x20, 0x35, 0xf1, 0x9e, 0x99, 0x05, 0xee, 0x78, 0x97, 0x78, 0xf7, 0x4a, 0xca, 0xa0,
    0xbf, 0x00, 0x62, 0xf5, 0xeb, 0x84, 0xbd, 0xf8, 0x8f, 0x6e, 0x35, 0xd0, 0xfb, 0x06, 0xd4, 0xb2, 0x3e, 0x8e, 0xf9, 0x94, 0xc2, 0xac, 0x9e, 0x3f,
    0x4d, 0x6c, 0x34, 0x0b, 0xf6, 0x78, 0xfa, 0xb8, 0xc3, 0x7c, 0x4a, 0x6b, 0x19, 0x3e, 0x68, 0x2d, 0xe4, 0x30, 0x7b, 0x41, 0x27, 0x30, 0xdb, 0x26,
    0x44, 0xed, 0xf7, 0x9e, 0x94, 0xe7, 0xd5, 0xfb, 0x0c, 0x10, 0x4e, 0xda, 0x5b, 0x0d, 0xa4, 0xda, 0x4c, 0x83, 0xcb, 0x75, 0xa0, 0xdf, 0x6e, 0x07,
    0x9f, 0x5b, 0xab, 0x2d, 0xa2, 0x55, 0x84, 0x35, 0x3d, 0x0d, 0xb3, 0x8b, 0x21, 0xa0, 0x45, 0x76, 0x61, 0x12, 0x81, 0x66, 0x2b, 0x4b, 0xbd, 0x03,
    0x44, 0x6f, 0x96, 0x90, 0x03, 0xed, 0xee, 0x76, 0x43, 0xa3, 0x5b, 0x5a, 0xb6, 0xf6, 0x69, 0x88, 0x9a, 0x1d, 0x03, 0x3b, 0x5f, 0x82, 0x66, 0x77,
    0x10, 0x4d, 0x8d, 0x1c, 0x18, 0x85, 0x0f, 0x94, 0xff, 0xdd, 0x3e, 0x40, 0xd4, 0x0c, 0xfc, 0xac, 0x37, 0x9e, 0x34, 0x70, 0x7a, 0xbf, 0x88, 0x51,
    0xf7, 0xb3, 0x2b, 0x4f, 0xd4, 0x5d, 0xa8, 0x6a, 0x95, 0x31, 0xa2, 0x6f, 0x50, 0x42, 0x97, 0x18, 0x8d, 0x68, 0xc2, 0x8e, 0xfe, 0xf5, 0xa6, 0x91,
    0xa0, 0x9d, 0x91, 0x74, 0x2a, 0x63, 0xd6, 0xae, 0xc7, 0x83, 0x4e, 0xff, 0xdd, 0xa2, 0x45, 0xa3, 0x49, 0x3d, 0x5e, 0x83, 0x24, 0xd5, 0xc6, 0x9e,
    0x8e, 0xfd, 0x44, 0xd1, 0xf7, 0x9e, 0xc1, 0x12, 0xc8, 0x1a, 0xb2, 0xe6, 0x5c, 0xb3, 0x60, 0x6c, 0xef, 0x50, 0x12, 0x76, 0xaa, 0x1b, 0x04, 0x43,
    0x1e, 0xd5, 0x2e, 0xff, 0xdb, 0xff, 0x27, 0xfa, 0x1b, 0xba, 0x82, 0xfe, 0x20, 0xf5, 0x96, 0x8f, 0xa0, 0x6d, 0x8d, 0xfd, 0xf1, 0x78, 0x0f, 0x48,
    0x0c, 0xf2, 0xa2, 0xde, 0x7f, 0x63, 0x4f, 0x4c, 0xd0, 0x92, 0x4e, 0x04, 0x7f, 0x19, 0xc5, 0xde, 0x38, 0x51, 0xb7, 0xeb, 0x86, 0x81, 0x82, 0xb6,
    0x92, 0xba, 0xf3, 0x21, 0xda, 0x6e, 0x8c, 0xd6, 0xbd, 0x78, 0xaf, 0xb4, 0x1c, 0x36, 0xa3, 0xe0, 0x3b, 0xe2, 0x0f, 0x9e, 0x0b, 0x51, 0xaf, 0x7d,
    0x0d, 0xdb, 0x12, 0xa3, 0x35, 0x37, 0xde, 0xf5, 0x83, 0x9c, 0x77, 0x34, 0xd7, 0x79, 0xe0, 0x36, 0x68, 0xbb, 0xe4, 0xea, 0xc4, 0x03, 0xfa, 0x8c,
    0xbe, 0x21, 0xc3, 0xdf, 0xc5, 0x68, 0x6d, 0xc3, 0x1b, 0xbc, 0x9d, 0xf7, 0xfd, 0x37, 0x0b, 0xbe, 0x47, 0x12, 0xfd, 0x5c, 0xc6, 0x9e, 0xde, 0xf6,
    0x3e, 0xb6, 0xb6, 0x26, 0x94, 0x14, 0x4d, 0xe3, 0x24, 0x12, 0x2c, 0xea, 0x8c, 0x13, 0xb5, 0xf6, 0x22, 0xfd, 0x3f, 0x47, 0xf4, 0x6d, 0xa6, 0x1a,
    0xd5, 0xcd, 0xef, 0x36, 0x91, 0xa2, 0x81, 0xdf, 0x76, 0x67, 0xfb, 0x7b, 0x4d, 0xaa, 0x27, 0xe7, 0xed, 0x08, 0x1b, 0x89, 0x6f, 0x47, 0xea, 0x6e,
    0xed, 0xf8, 0xa7, 0x3c, 0x6d, 0x5a, 0x9d, 0xa2, 0x97, 0xf6, 0x89, 0xa0, 0xbb, 0x14, 0xf3, 0x0f, 0x55, 0x2a, 0x2c, 0x87, 0xf7, 0x1f, 0xce, 0xed,
    0xba, 0x11, 0x1d, 0x87, 0x5e, 0xe9, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

fn catplay_oem_icon() -> OemIcon {
    OemIcon {
        image_data: PlistByteArray::from(CATPLAY_OEM_ICON_PNG.to_vec()),
        height_pixels: CATPLAY_OEM_ICON_PX,
        width_pixels: CATPLAY_OEM_ICON_PX,
        prerendered: true.into(),
    }
}

pub struct CarManager {
    status: Option<crate::status::CarStatusSession>,
    // TODO dont wrap the ref with TeardownGuard...
    car_state: TeardownGuard<AirPlayTransmitterProxyRef>,
    car_had_record: bool,
    car_media_clock: MediaClockBox,

    iphone_peer: Option<IphonePeer>,
    /// Touch contact last forwarded to the phone as pressed: device uuid and the
    /// 5-byte report. Cleared by any later report for that device and by peer changes.
    phone_contact: Option<(String, [u8; 5])>,
    phone_source: Option<OutputLease>,
    pending_phone_drain: Option<oneshot::Receiver<()>>,
    pending_phone_admission: Option<(PhoneSession, AirPlayReceiverHandleRef, oneshot::Sender<RtspResult<()>>)>,
    /// Controller features enabled for the current iPhone session.
    iphone_features: Vec<ControllerFeature>,
    cmd_next: Option<CommandPending>,

    tx_closed: Option<AirPlayTransmitterSessionError>,

    overlay: OverlayManager,
    video_profile: crate::headunit_video_profile::ResolvedHeadUnitVideoProfile,
    bluetooth_adapter: String,
    alt_screen: AltScreenManager,

    modes: ModesArbiter,
    initial_screen_steal_attempted: bool,
    night_mode: bool,

    tx_current: Option<LazyAsync<RtspResult<()>>>,
    tx_queue: VecDeque<BoxFuture<'static, RtspResult<()>>>,
    pending_screen_setup: Option<oneshot::Receiver<TeardownGuard<ScreenTransmitProxy>>>,
    pending_mirror_drain: Option<oneshot::Receiver<u64>>,
    pending_mirror_source: Option<PendingMirrorSource>,
    pending_mirror_setup: Option<oneshot::Receiver<(u64, RtspResult<(ExclusiveScreenTransport, Option<ExclusiveAudioTransport>)>)>>,
    pending_mirror_cleanup: Option<oneshot::Receiver<u64>>,
    pending_audio_anchors: Option<PendingAudioAnchors>,
    mirror_cleanup_ack: Option<u64>,
    mirror_requests: Option<mpsc::Receiver<MirrorOwnerRequest>>,
    mirror_authority: Option<AuthorityReader>,

    error: Option<CarManagerError>,
    proxy_rx: mpsc::UnboundedReceiver<TxAdapterOp>,
}

struct PendingMirrorSource {
    socket: AuthenticatedMirrorSocket,
    capabilities: H264Capabilities,
    latency: Duration,
    audio: Option<MirrorAudioAdmission>,
    fence: SetupFence,
}

/// Holds both negotiated leases without installing either writer.
struct PendingAudioAnchors {
    epoch: u64,
    issued_at: Instant,
    deadline: Instant,
    screen: ExclusiveScreenTransport,
    car: ExclusiveAudioTransport,
    source: catplay_carplay::carplay_rx::sink::VerifiedAudioTransport,
    reply: oneshot::Receiver<Result<AudioAnchorEvidence, MirrorError>>,
}
impl PendingAudioAnchors {
    fn begin(
        epoch: u64,
        screen: ExclusiveScreenTransport,
        car: ExclusiveAudioTransport,
        audio: MirrorAudioAdmission,
        latency: Duration,
        now: Instant,
    ) -> Result<Self, MirrorError> {
        if !car.matches_screen(&screen.lease)
            || !audio.transport.control_trust().valid()
            || car.format() != audio.transport.format()
            || epoch == 0
            || !(Duration::from_millis(32)..=Duration::from_millis(100)).contains(&latency)
        {
            return Err(MirrorError::Permission);
        }
        let deadline = now + latency;
        let (reply, receiver) = oneshot::channel();
        audio
            .anchor_request
            .send(AudioAnchorRequest {
                epoch,
                source_stream_id: audio.transport.stream_id(),
                car_setup: car.response().clone(),
                format: car.format(),
                issued_at: now,
                deadline,
                reply,
            })
            .map_err(|_| MirrorError::Permission)?;
        Ok(Self {
            epoch,
            issued_at: now,
            deadline,
            screen,
            car,
            source: audio.transport,
            reply: receiver,
        })
    }

    fn live(&self, now: Instant) -> bool {
        // matches_screen checks BOTH live leases and the exact control handle.
        now < self.deadline && self.car.matches_screen(&self.screen.lease) && self.source.control_trust().valid()
    }

    fn validate(&self, evidence: &AudioAnchorEvidence, now: Instant) -> Result<(), MirrorError> {
        if !self.live(now)
            || evidence.epoch != self.epoch
            || evidence.source_stream_id != self.source.stream_id()
            || evidence.car_stream_id != self.car.response().stream_connection_id
            || evidence.ssrc == 0
            || evidence.observed_at < self.issued_at
            || evidence.observed_at > now
            || self
                .source
                .map_source_timestamp(evidence.source_anchor.source_timestamp)
                .is_none_or(|pts| {
                    pts.saturating_duration_since(evidence.car_anchor.pts)
                        .max(evidence.car_anchor.pts.saturating_duration_since(pts))
                        > Duration::from_nanos(1)
                })
        {
            return Err(MirrorError::Permission);
        }
        Ok(())
    }
}

impl catplay_util::EventSleeper for PendingAudioAnchors {
    async fn sleep(&mut self) -> Option<EventToken> {
        event_select!(self.reply, catplay_util::deadline(self.deadline))
    }
}

struct IphonePeer {
    car_to_iphone_proxy: FuturesOrdered<CarToIphoneCommandTask>,
    iphone: AirPlayReceiverHandleRef,
}

#[derive(Debug, Clone, thiserror::Error)]
enum CarManagerError {
    #[error("iPhone did not respond to command {0}, violating TX session sanity")]
    IphoneCommandTimeout(CommandType),
    #[error("iPhone disconnected while command proxies were inflight")]
    IphoneDisconnectedDuringProxy,

    #[error("Car failed to respond to RTSP command: {0}")]
    CarFailedToRespond(RtspError),
    #[error("Car failed screen SETUP: {0}")]
    CarFailedScreenSetup(RtspError),

    #[error("Car disconnected from RTSP session: {0}")]
    TxDisconnect(#[from] AirPlayTransmitterSessionError),
}

impl CarManager {
    pub async fn new(
        car: TeardownGuard<AirPlayTransmitterProxyRef>,
        proxy_rx: mpsc::UnboundedReceiver<TxAdapterOp>,
        persist_dir: Option<PathBuf>,
        bluetooth_adapter: String,
    ) -> RtspResult<Self> {
        Self::new_with_status(
            car,
            proxy_rx,
            persist_dir,
            bluetooth_adapter,
            None,
            crate::headunit_video_profile::HeadUnitVideoProfiles::default(),
        )
        .await
    }

    pub(crate) async fn new_with_status(
        car: TeardownGuard<AirPlayTransmitterProxyRef>,
        proxy_rx: mpsc::UnboundedReceiver<TxAdapterOp>,
        persist_dir: Option<PathBuf>,
        bluetooth_adapter: String,
        status: Option<crate::status::StatusPublisher>,
        video_profiles: crate::headunit_video_profile::HeadUnitVideoProfiles,
    ) -> RtspResult<Self> {
        let info = car.info_cached();
        let video_profile = video_profiles.resolve(info);
        let car_media_clock = car.media_clock();
        let screen = info.displays.first().ok_or(RtspError::Unknown)?;

        let (width, height, fps, dpi) = (
            screen.width_pixels,
            screen.height_pixels,
            screen.max_fps.unwrap_or(30),
            screen.dpi(),
        );
        // Fire and forget: storage never delays or fails the session.
        crate::headunit_inventory::record_in_background(persist_dir.as_deref(), info, car.enabled_features());
        let mut overlay = OverlayManager::new(width, height, fps, dpi, persist_dir, &bluetooth_adapter);
        // Attach the production split backend before any saved dashboard layout
        // reaches the overlay, so the startup layout is capability-checked too.
        overlay.set_split_backend(Some(Box::new(ProductionSplitBackend::from_runtime())));
        // A car that reports no night mode keeps the default Night theme.
        if let Some(night_mode) = info.night_mode.clone() {
            overlay.set_night_mode(*night_mode);
        }
        if std::env::var("CATPLAY_NATIVE_DASHBOARD").as_deref() == Ok("1") && info.displays.len() == 1 {
            let dashboard = crate::ui::native_dashboard::controller::Controller::negotiate(screen, &info.hid_devices);
            match dashboard {
                Ok(mut dashboard) => {
                    // The single opt-in for experimental layout features, default off.
                    if std::env::var("CATPLAY_LAYOUT_DESIGNER").as_deref() == Ok("1") {
                        dashboard.enable_layout_designer();
                        if let Some(path) = crate::layout_config::source() {
                            dashboard.set_layout_config(path.to_owned());
                        }
                    }
                    overlay.set_dashboard(Some(dashboard));
                    overlay.set_phone_bridge(crate::phone_picker::PhoneBridge::shared());
                    // Opt-in: unset means no preview and no file access.
                    if let Some(dir) = std::env::var_os("CATPLAY_IDLE_CLIPS_DIR").filter(|d| !d.is_empty()) {
                        overlay.set_idle_clips(crate::airplay::IdleClip::load_dir(std::path::Path::new(&dir)));
                    }
                }
                Err(reason) => warn!("Native dashboard unavailable: {reason:?}; using the waiting screen"),
            }
        }

        let status = status.map(|publisher| {
            let session = publisher.car_connected(
                crate::status::Dimensions::observed(width, height, screen.max_fps, dpi as f64),
                car.enabled_features()
                    .contains(&ControllerFeature::AltScreen),
            );
            session.observe_headunit(info, car.enabled_features());
            session
        });
        Ok(Self {
            status,
            car_media_clock,
            car_had_record: false,
            iphone_peer: None,
            phone_contact: None,
            phone_source: None,
            pending_phone_drain: None,
            pending_phone_admission: None,
            iphone_features: Default::default(),
            cmd_next: None,
            overlay,
            video_profile,
            bluetooth_adapter,
            alt_screen: Default::default(),
            tx_closed: None,

            tx_queue: Default::default(),
            night_mode: *info.night_mode.clone().unwrap_or_default(),
            modes: ModesArbiter::new(&info.modes),
            initial_screen_steal_attempted: false,
            error: None,
            pending_screen_setup: Default::default(),
            pending_mirror_drain: None,
            pending_mirror_source: None,
            pending_mirror_setup: None,
            pending_mirror_cleanup: None,
            pending_audio_anchors: None,
            mirror_cleanup_ack: None,
            mirror_requests: None,
            mirror_authority: None,
            car_state: car,
            proxy_rx,
            tx_current: None,
        })
    }

    /// Install an explicitly trusted local control port before starting
    /// the worker. Default CarPlay operation has no admission port.
    pub fn attach_airplay_owner(&mut self) -> Result<MirrorOwnerPort, MirrorError> {
        if self.mirror_requests.is_some() {
            return Err(MirrorError::Permission);
        }
        let (port, requests) = MirrorOwnerPort::channel();
        self.mirror_requests = Some(requests);
        Ok(port)
    }

    fn reconcile_airplay_owner(&mut self) {
        let update = self
            .mirror_authority
            .as_ref()
            .map(|feed| feed.current(Instant::now()));
        match update {
            Some(Ok(authority)) => {
                if self.update_airplay_authority(authority).is_err() && self.overlay.mirror_phase() == DisplayPhase::RestoreRequired {
                    self.mirror_authority.take();
                }
            }
            Some(Err(_)) => {
                self.revoke_airplay();
                self.mirror_authority.take();
            }
            None => {}
        }
        let request = self.mirror_requests.as_mut().and_then(|rx| rx.take());
        match request {
            Some(MirrorOwnerRequest::Admit(admission, reply)) => {
                let admission = *admission;
                let result = admission
                    .authority
                    .current(Instant::now())
                    .and_then(|authority| {
                        let mut source = AuthenticatedMirrorSocket::from_verified_transport(
                            admission.transport,
                            admission.config,
                            authority,
                            Instant::now(),
                        )?;
                        source.bind_authority_feed(admission.authority.clone())?;
                        self.reserve_airplay(authority, source, admission.capabilities, admission.latency, admission.audio)
                    });
                if result.is_ok() {
                    self.mirror_authority = Some(admission.authority);
                }
                if reply.send(result).is_err() && result.is_ok() {
                    self.revoke_airplay();
                }
            }
            Some(MirrorOwnerRequest::Restored(epoch, reply)) => {
                let result = self.acknowledge_airplay_restored(epoch);
                if result.is_ok() {
                    self.mirror_authority.take();
                }
                let _ = reply.send(result);
            }
            Some(MirrorOwnerRequest::Revoke(reply)) => {
                self.revoke_airplay();
                self.mirror_authority.take();
                let _ = reply.send(Ok(()));
            }
            None => {}
        }
    }

    pub fn tx_idle(&self) -> bool {
        match self.tx_current.as_ref() {
            None => true,
            Some(v) if v.is_ready() => true,
            _ => false,
        }
    }

    /// Reserve the display through the same serialized transaction
    /// queue as ordinary screen setup/teardown. The authority provider
    /// is external; this is not a parking detector or an enabled endpoint.
    fn reserve_airplay(
        &mut self,
        authority: Authority,
        mut socket: AuthenticatedMirrorSocket,
        capabilities: H264Capabilities,
        latency: Duration,
        audio: Option<MirrorAudioAdmission>,
    ) -> Result<(), MirrorError> {
        if self.iphone_peer.is_some()
            || self.pending_phone_drain.is_some()
            || self.pending_phone_admission.is_some()
            || !self.car_had_record
            || !self.modes.has_screen()
            || self.pending_screen_setup.is_some()
            || self.pending_mirror_drain.is_some()
            || self.pending_mirror_setup.is_some()
            || self.pending_mirror_cleanup.is_some()
            || self.pending_mirror_source.is_some()
            || self.pending_audio_anchors.is_some()
            || !socket.has_verified_control()
            || socket.epoch() != authority.epoch
            || socket.terminal().is_some()
            || !self.tx_idle()
            || !self.tx_queue.is_empty()
        {
            return Err(MirrorError::Permission);
        }
        if let Some(audio) = audio.as_ref() {
            if !(Duration::from_millis(32)..=Duration::from_millis(100)).contains(&latency)
                || audio.anchor_request.is_canceled()
                || !socket
                    .control_trust()
                    .is_some_and(|t| t.same_session(audio.transport.control_trust()))
            {
                return Err(MirrorError::Permission);
            }
        }
        socket.update_authority(authority, Instant::now())?;
        let normal = self.overlay.reserve_mirror(authority)?;
        self.mirror_cleanup_ack = None;
        self.pending_mirror_source = Some(PendingMirrorSource {
            socket,
            capabilities,
            latency,
            audio,
            fence: SetupFence::new(),
        });
        let tx = self.car_state.clone();
        let (done, completion) = oneshot::channel();
        let epoch = authority.epoch;
        self.pending_mirror_drain = Some(completion);
        self.tx_queue.push_back(
            async move {
                drop(normal);
                tx.drain_teardown_queue().await?;
                done.send(epoch).map_err(|_| RtspError::Closed)
            }
            .boxed(),
        );
        Ok(())
    }

    pub fn update_airplay_authority(&mut self, authority: Authority) -> Result<(), MirrorError> {
        if !self.modes.has_screen() {
            self.revoke_airplay();
            return Err(MirrorError::Permission);
        }
        if let Err(error) = self.overlay.update_mirror_authority(authority) {
            if self.overlay.mirror_phase() == DisplayPhase::RestoreRequired {
                self.revoke_airplay();
            }
            return Err(error);
        }
        if let Some(source) = self.pending_mirror_source.as_mut() {
            if let Err(e) = source.socket.update_authority(authority, Instant::now()) {
                self.revoke_airplay();
                return Err(e);
            }
        }
        Ok(())
    }

    pub fn revoke_airplay(&mut self) {
        self.pending_audio_anchors.take();
        self.pending_mirror_source.take();
        self.overlay.revoke_mirror();
    }

    /// Only after exclusive TEARDOWN acknowledgment AND independent
    /// confirmation of safe display restoration or complete session reset.
    pub fn acknowledge_airplay_restored(&mut self, epoch: u64) -> Result<(), MirrorError> {
        if self.mirror_cleanup_ack != Some(epoch)
            || self.pending_mirror_drain.is_some()
            || self.pending_mirror_setup.is_some()
            || self.pending_mirror_cleanup.is_some()
            || self.pending_audio_anchors.is_some()
            || self.pending_screen_setup.is_some()
        {
            return Err(MirrorError::Permission);
        }
        self.overlay.acknowledge_mirror_restored(epoch)?;
        self.mirror_cleanup_ack = None;
        Ok(())
    }

    fn accept_mirror_setup(
        &mut self,
        epoch: u64,
        screen: ExclusiveScreenTransport,
        car_audio: Option<ExclusiveAudioTransport>,
    ) -> Result<(), MirrorError> {
        let source = self
            .pending_mirror_source
            .as_mut()
            .ok_or(MirrorError::Epoch)?;
        match (source.audio.take(), car_audio) {
            (Some(audio), Some(car)) => {
                self.pending_audio_anchors = Some(PendingAudioAnchors::begin(
                    epoch,
                    screen,
                    car,
                    audio,
                    source.latency,
                    Instant::now(),
                )?);
                Ok(())
            }
            (None, None) => {
                let source = self
                    .pending_mirror_source
                    .take()
                    .ok_or(MirrorError::Epoch)?;
                let bridge = AuthenticatedMirrorBridge::from_transport(source.socket, screen, source.capabilities, source.latency)?;
                self.overlay.install_mirror(bridge)
            }
            _ => Err(MirrorError::Permission),
        }
    }

    fn reconcile_audio_anchors(&mut self) {
        let now = Instant::now();
        let Some(pending) = self.pending_audio_anchors.as_mut() else {
            return;
        };
        if self.overlay.mirror_phase() != DisplayPhase::AwaitingMirror
            || self.overlay.mirror_epoch() != pending.epoch
            || !self.modes.has_screen()
            || self.iphone_peer.is_some()
            || !pending.live(now)
        {
            self.revoke_airplay();
            return;
        }
        let Some(response) = pending.reply.take() else {
            return;
        };
        let pending = self.pending_audio_anchors.take().unwrap();
        let result = (|| {
            let evidence = response.map_err(|_| MirrorError::Permission)??;
            pending.validate(&evidence, now)?;
            let source = self
                .pending_mirror_source
                .take()
                .ok_or(MirrorError::Epoch)?;
            let authority = source
                .socket
                .authority_feed()
                .ok_or(MirrorError::Permission)?
                .clone();
            // current() already denies revoked, stale, unknown or ineligible authority.
            if authority.current(now)?.epoch != pending.epoch {
                return Err(MirrorError::Epoch);
            }
            let mut bridge = AuthenticatedMirrorBridge::from_transport(source.socket, pending.screen, source.capabilities, source.latency)?;
            let output = crate::airplay_audio_output::NativeAudioOutput::from_transport(
                pending.car,
                evidence.car_anchor,
                authority,
                now,
                source.latency,
            )?;
            let companion = crate::airplay_audio_bridge::NativeAudioBridge::from_verified_transport(
                pending.source,
                output,
                evidence.source_anchor,
                evidence.ssrc,
                now,
                source.latency,
            )?;
            bridge.attach_audio(companion)?;
            if Instant::now() >= pending.deadline {
                return Err(MirrorError::Permission);
            }
            self.overlay.install_mirror(bridge)
        })();
        if result.is_err() {
            self.revoke_airplay();
        }
    }

    fn reconcile_airplay_transaction(&mut self) {
        // Do not adopt even a successful transport if the pending
        // input has expired during the negotiation.
        if self.pending_mirror_source.as_mut().is_some_and(|s| {
            s.socket.tick(Instant::now()).is_err()
                || s.socket.terminal().is_some()
                || s.audio
                    .as_ref()
                    .is_some_and(|a| a.anchor_request.is_canceled())
        }) {
            self.revoke_airplay();
        }
        let phase = self.overlay.mirror_phase();
        if phase == DisplayPhase::RestoreRequired {
            // Cancel queued transmitter work before observing late
            // completions, including revocation by the overlay itself.
            self.pending_audio_anchors.take();
            self.pending_mirror_source.take();
        }
        let epoch = self.overlay.mirror_epoch();
        // A delayed SETUP completion can never activate a revoked epoch.
        // Keep the completion receiver until the transaction ends, so
        // dropping the transport precedes cleanup.
        if let Some(completion) = self.pending_mirror_setup.as_mut()
            && let Some(result) = completion.take()
        {
            self.pending_mirror_setup.take();
            match result {
                Ok((completed, Ok((transport, car_audio))))
                    if completed == epoch
                        && phase == DisplayPhase::AwaitingMirror
                        && self.modes.has_screen()
                        && self.iphone_peer.is_none() =>
                {
                    if self
                        .accept_mirror_setup(epoch, transport, car_audio)
                        .is_err()
                    {
                        self.revoke_airplay();
                    }
                }
                _ => self.revoke_airplay(),
            }
        }

        self.reconcile_audio_anchors();

        if let Some(completion) = self.pending_mirror_cleanup.as_mut()
            && let Some(result) = completion.take()
        {
            self.pending_mirror_cleanup.take();
            if matches!(result,Ok(done) if done==epoch && self.overlay.mirror_phase()==DisplayPhase::RestoreRequired) {
                self.mirror_cleanup_ack = Some(epoch);
            } else {
                self.revoke_airplay();
            }
        }

        match self.overlay.mirror_phase() {
            DisplayPhase::AwaitingMirror
                if self.pending_mirror_setup.is_none() && self.pending_mirror_drain.is_none() && self.pending_audio_anchors.is_none() =>
            {
                let Some(source) = self.pending_mirror_source.as_ref() else {
                    self.revoke_airplay();
                    return;
                };
                if !self.modes.has_screen() || self.iphone_peer.is_some() {
                    self.revoke_airplay();
                    return;
                }
                let latency = source.latency;
                let audio = source.audio.as_ref().map(|a| a.transport.format());
                let Some((authority, control)) = source
                    .socket
                    .authority_feed()
                    .zip(source.socket.control_trust())
                else {
                    self.revoke_airplay();
                    return;
                };
                let allow = source
                    .fence
                    .predicate(authority.clone(), control.clone(), epoch);
                let tx = self.car_state.clone();
                let (done, completion) = oneshot::channel();
                self.pending_mirror_setup = Some(completion);
                self.tx_queue.push_back(
                    async move {
                        // Transfer result (including failure) to the owner.
                        // The transmitter keeps uncertain SETUP reserved.
                        let result = tx.setup_exclusive_av(latency, audio, allow).await;
                        done.send((epoch, result)).map_err(|_| RtspError::Closed)
                    }
                    .boxed(),
                );
            }
            DisplayPhase::RestoreRequired => {
                self.pending_audio_anchors.take();
                self.pending_mirror_source.take();
                if self.pending_mirror_drain.is_none()
                    && self.pending_mirror_setup.is_none()
                    && self.pending_mirror_cleanup.is_none()
                    && self.mirror_cleanup_ack != Some(epoch)
                {
                    let tx = self.car_state.clone();
                    let (done, completion) = oneshot::channel();
                    self.pending_mirror_cleanup = Some(completion);
                    self.tx_queue.push_back(
                        async move {
                            tx.drain_teardown_queue().await?;
                            done.send(epoch).map_err(|_| RtspError::Closed)
                        }
                        .boxed(),
                    );
                }
            }
            _ => {}
        }
    }

    pub fn recover_inflight(cmd: &mut CommandPending) {
        match cmd.command().get_type() {
            CommandType::ForceKeyFrame
            | CommandType::RequestSiri
            | CommandType::RequestUI
            | CommandType::SetNightMode
            | CommandType::SetLimitedUI
            | CommandType::HidSendReport => {
                warn!("Recovering inflight {} by returning 200 OK", cmd.command().get_type());
                cmd.respond_ok();
            }
            CommandType::ChangeModes => {
                warn!("Recovering inflight ChangeModes by returning an error to the car");
                let _ = cmd.respond_plist(HttpStatus::Ok, ChangeModesResponse::error(2));
            }
            command_type if command_type.is_playback() => {
                warn!("Recovering inflight playback command {command_type} by returning 200 OK");
                cmd.respond_ok();
            }
            _ => {}
        }
    }

    pub fn background(self) {
        tokio::spawn(async move { self.worker().await });
    }

    pub async fn worker(mut self) {
        debug!("worker start");

        loop {
            if let Err(err) = self.reconcile().await {
                if let Some(status) = self.status.as_ref() {
                    status.failed();
                }
                error!("Exiting CarManager because of err: {err}");
                return;
            }

            self.sleep().await.unwrap();
        }
    }

    async fn sleep(&mut self) -> Option<EventToken> {
        let tx = self.car_state.clone();

        if self.tx_idle()
            && let Some(task) = self.tx_queue.pop_front()
        {
            self.tx_current.replace(LazyAsync::new(move || task));
        }

        event_select!(
            self.overlay,
            self.alt_screen,
            self.proxy_rx,
            self.pending_screen_setup,
            self.pending_mirror_drain,
            self.pending_phone_drain,
            self.pending_mirror_setup,
            self.pending_audio_anchors,
            self.pending_mirror_cleanup,
            self.mirror_requests,
            filling_slot(&mut self.cmd_next, tx.pop_command()),
            filling_slot_value(&mut self.tx_closed, tx.closed()),
            self.iphone_peer
                .as_mut()
                .map(|p| &mut p.car_to_iphone_proxy),
            self.tx_current
        )
    }

    async fn reconcile(&mut self) -> Result<(), CarManagerError> {
        if !self.car_had_record {
            self.car_had_record = true;
            let tx = self.car_state.clone();
            self.tx_queue.push_back(
                async move {
                    let ret = tx.record().boxed().await;
                    catplay_util::sleep(Duration::from_millis(50)).await;

                    ret
                }
                .boxed(),
            );
        }

        if let Some(err) = self.tx_closed.clone() {
            return Err(err)?;
        }

        if let Some(err) = self.error.clone() {
            return Err(err)?;
        }

        if let Some(tx_current) = self.tx_current.as_mut()
            && let Some(Err(err)) = tx_current.as_ref()
        {
            return Err(CarManagerError::CarFailedToRespond(err.clone()));
        }

        if let Some(err) = self.tx_closed.take() {
            return Err(CarManagerError::TxDisconnect(err));
        }

        if let Some(completion) = self.pending_phone_drain.as_mut()
            && let Some(result) = completion.take()
        {
            self.pending_phone_drain.take();
            // A dropped completion is not evidence of downstream teardown.
            result.map_err(|_| CarManagerError::CarFailedToRespond(RtspError::Closed))?;
            if let Some((source, handle, admitted)) = self.pending_phone_admission.take() {
                self.admit_phone(source, handle, admitted);
            }
        }

        if let Some(completion) = self.pending_mirror_drain.as_mut()
            && let Some(result) = completion.take()
        {
            self.pending_mirror_drain.take();
            match result {
                Ok(epoch) => {
                    if self.overlay.acknowledge_normal_drained(epoch).is_err() {
                        self.overlay.revoke_mirror();
                    }
                }
                Err(_) => self.overlay.revoke_mirror(),
            }
        }

        if let Some(os) = self.pending_screen_setup.as_mut()
            && let Some(Ok(screen)) = os.take()
        {
            self.pending_screen_setup.take();
            self.overlay.set_car_peer(screen);
        }

        if let Some(peer) = self.iphone_peer.as_mut()
            && let Some(mut completed) = peer.car_to_iphone_proxy.take()
        {
            if !completed.cmd.is_complete() {
                warn!(
                    "Recovering car command {:?} after iPhone proxy ended without response",
                    completed.command
                );
                Self::recover_inflight(&mut completed.cmd);

                // TODO: if recover_inflight did nothing, throw sanity error here
            } else if let Command::ChangeModes(ref _v) = completed.command
                && let Some(resp) = completed.response
                && let Ok(p) = resp.get_plist()
            {
                // TODO: if command completed without response, there probably should be a seperate path
                // that clears FIFO state
                warn!("FIFO on_peer_change_modes_end {p:?}");
                self.modes.on_peer_change_modes_end(&p);
            }
        }

        if let Some(op) = self.proxy_rx.take() {
            self.dispatch_tx_op(op);
        }

        if let Some(cmd) = self.cmd_next.take() {
            self.dispatch_car_command(cmd).await;
        }

        self.flush_modes();

        // Don't attempt to forcefully steal Screen if we have a peer and arbitration is active as that will be glitchy
        if self.iphone_peer.is_none() && !self.initial_screen_steal_attempted {
            self.initial_screen_steal_attempted = true;
            self.modes
                .try_steal_screen(ResourceTransferPriority::NiceToHave);
        }
        self.flush_modes();

        self.reconcile_airplay_owner();
        let phone = self.iphone_peer.is_some();
        let phone_state = self
            .status
            .as_ref()
            .map(|status| crate::ui::native_dashboard::presentation::PhoneState::from_link(status.phone_link(phone)));
        self.overlay
            .reconcile(self.modes.has_screen(), phone_state)
            .await;
        self.reconcile_airplay_transaction();

        if let Some(screen) = self.alt_screen.reconcile().await {
            self.schedule_alt_screen_teardown(screen);
        }

        self.publish_status();
        Ok(())
    }

    fn publish_status(&mut self) {
        if let Some(status) = self.status.as_ref() {
            use crate::status::DisplayState;
            let main = if self.overlay.has_car_peer() {
                DisplayState::Active
            } else if self.pending_screen_setup.is_some() {
                DisplayState::Negotiated
            } else {
                DisplayState::Inactive
            };
            status.observe(self.iphone_peer.is_some(), main, self.alt_screen.status_state());
        }
    }

    pub fn flush_modes(&mut self) {
        // This enforces very important ordering
        // iPhone takes screen: modesChanged, SETUP
        // Accessory takes screen: modesChanged, TEARDOWN

        if self.modes.modes_dirty() {
            self.modes.clear_dirty();

            let modes = self.modes.modes_mut().serialize_to_state();
            info!("Modes dirty, scheduling modesChanged {modes:?}");

            let tx = self.car_state.clone();
            self.tx_queue
                .push_back(async move { tx.assert_modes(modes).await }.boxed());
        }

        if !self.modes.has_screen() || self.iphone_peer.is_some() {
            self.revoke_airplay();
        }
        if self.modes.has_screen()
            && self.overlay.normal_screen_allowed()
            && !self.overlay.has_car_peer()
            && self.pending_screen_setup.is_none()
        {
            info!("Scheduling screen SETUP");
            // Ensure screen is SETUP
            let tx = self.car_state.clone();

            let (otx, orx) = oneshot::channel();
            self.pending_screen_setup.replace(orx);
            let modes = self.modes.modes_mut().serialize_to_state();

            self.tx_queue.push_back(
                async move {
                    tx.assert_modes(modes).await?;

                    warn!("Screen SETUP start");
                    let screen = tx.setup_screen(Duration::from_millis(25)).await?;
                    warn!("Screen SETUP end");
                    otx.send(screen).map_err(|_| RtspError::Closed)
                }
                .boxed(),
            );
        } else if !self.modes.has_screen() && self.overlay.has_car_peer() && self.pending_screen_setup.is_none() {
            // Ensure screen is TEARDOWN
            info!("Scheduling screen TEARDOWN");

            let screen = self.overlay.drop_car_peer();
            let tx = self.car_state.clone();
            let modes = self.modes.modes_mut().serialize_to_state();

            self.tx_queue.push_back(
                async move {
                    drop(screen);
                    tx.drain_teardown_queue().await?;
                    tx.assert_modes(modes).await?;
                    Ok(())
                }
                .boxed(),
            );
        }
    }

    fn schedule_alt_screen_setup(&mut self, source: OutputLease, uuid: Option<String>) {
        info!("Scheduling alt screen SETUP for display {uuid:?}");

        let tx = self.car_state.clone();
        let (otx, orx) = oneshot::channel();
        self.alt_screen.set_pending_setup(orx);

        self.tx_queue.push_back(
            async move {
                // A SETUP queued behind a phone disconnect must not reach the
                // car on behalf of the retired phone.
                if source.retired() { return Ok(()); }
                warn!("Alt screen SETUP start");
                match tx.setup_alt_screen(Duration::from_millis(25), uuid).await {
                    Ok(screen) => {
                        warn!("Alt screen SETUP end");
                        let _ = otx.send(screen);
                    }
                    // Not critical to session's sanity, the main screen continues to work without the alt screen
                    Err(err) => error!("Car failed alt screen SETUP: {err}"),
                }
                Ok(())
            }
            .boxed(),
        );
    }

    fn schedule_alt_screen_teardown(&mut self, screen: TeardownGuard<ScreenTransmitProxy>) {
        info!("Scheduling alt screen TEARDOWN");

        let tx = self.car_state.clone();
        self.tx_queue.push_back(
            async move {
                drop(screen);
                tx.drain_teardown_queue().await
            }
            .boxed(),
        );
    }

    fn sanity_error(&mut self, error: CarManagerError) {
        if self.error.is_none() {
            self.error.replace(error);
        }
    }

    pub fn dispatch_tx_op(&mut self, op: TxAdapterOp) {
        let TxAdapterOp { source, action } = op;
        let owns_output = self.phone_source.as_ref().is_some_and(|owner| owner.same(&source));
        match action {
            TxAdapterAction::IphoneConnected { handle, admitted } => {
                // Do not implicitly switch the physical head unit. The
                // receiver awaits this decision after acquiring its lock.
                if source.retired() || self.iphone_peer.is_some() {
                    if !owns_output { source.retire(); }
                    let result = if owns_output && !source.retired() {
                        Ok(())
                    } else {
                        Err(RtspError::UnexpectedState("relay output already owned or session retired".into()))
                    };
                    let _ = admitted.send(result);
                    return;
                }
                if self.pending_phone_drain.is_some() {
                    if self.pending_phone_admission.is_some() {
                        source.retire();
                        let _ = admitted.send(Err(RtspError::UnexpectedState("phone admission already pending".into())));
                    } else {
                        self.pending_phone_admission = Some((source, handle, admitted));
                    }
                } else {
                    self.admit_phone(source, handle, admitted);
                }
                return;
            }
            TxAdapterAction::IphoneDisconnected => {
                if owns_output {
                    self.on_peer_disconnect();
                } else if self.pending_phone_admission.as_ref().is_some_and(|(pending, _, _)| pending.same(&source)) {
                    source.retire();
                    self.pending_phone_admission.take();
                }
                return;
            }
            // /info is allowed before initial SETUP for the legacy path.
            // It is read-only with respect to CarManager phone ownership.
            TxAdapterAction::PatchInfo { mut info, patched } if !source.retired() && (owns_output || self.iphone_peer.is_none()) => {
                self.on_patch_info(&mut info);
                let _ = patched.send(info);
                return;
            }
            _ if !owns_output || source.retired() => return,
            action => {
                let lease = self.phone_source.as_ref().unwrap().clone();
                if !lease.retired() { self.dispatch_owned_tx_action(lease, action); }
            }
        }
    }

    fn admit_phone(
        &mut self,
        source: PhoneSession,
        handle: AirPlayReceiverHandleRef,
        admitted: oneshot::Sender<RtspResult<()>>,
    ) {
        let lease = match source.claim_output() {
            Ok(lease) => lease,
            Err(error) => {
                let _ = admitted.send(Err(error));
                source.retire();
                return;
            }
        };
        if admitted.send(Ok(())).is_err() || lease.retired() {
            lease.retire();
            return;
        }
        self.phone_source = Some(lease);
        self.on_peer_connected(handle);
    }

    fn dispatch_owned_tx_action(&mut self, source: OutputLease, action: TxAdapterAction) {
        match action {
            TxAdapterAction::IphoneConnected { .. } | TxAdapterAction::IphoneDisconnected | TxAdapterAction::PatchInfo { .. } => {}
            TxAdapterAction::ScreenChannel { channel } => {
                debug!("iPhone: screen");
                self.overlay.set_iphone_peer_screen(Some(channel));
            }
            TxAdapterAction::AltScreenChannel { channel, uuid } => {
                debug!("iPhone: alt screen");
                if let Some(screen) = self.alt_screen.set_iphone_screen(channel, uuid.clone()) {
                    self.schedule_alt_screen_teardown(screen);
                }
                self.schedule_alt_screen_setup(source, uuid);
            }
            TxAdapterAction::NegotiateFeatures { offered, enabled } => {
                let _ = enabled.send(self.on_negotiate_features(&offered));
            }
            TxAdapterAction::Modes { modes, .. } => {
                warn!("Peer modes updated: {modes:?}");
                self.modes.on_peer_modes_changed(&modes.serialize());
            }
            TxAdapterAction::Command { command, response } => {
                self.on_iphone_command_owned(&command, response, source);
            }
            TxAdapterAction::SetupAudio {
                latency,
                stream_type,
                audio_type,
                audio_format,
                pcm_format,
                duplex,
                response,
            } => {
                let tx = self.car_state.clone();
                // This notification is only for actual RTP audio SETUP.
                // Older detached callbacks are fenced to this car and stream.
                let audio_observer = self.status.as_ref().and_then(|status| status.begin_audio());
                self.tx_queue.push_back(
                    async move {
                        if source.retired() { return Ok(()); }
                        let result = AudioProxyUtil::open_audio(
                            tx, latency, stream_type, audio_type, audio_format,
                            pcm_format, duplex, audio_observer, &source,
                        ).await;
                        // A late completion must not hand a recorder to a retired phone.
                        if !source.retired() { let _ = response.send(result); }
                        Ok(())
                    }
                    .boxed(),
                );
            }
            TxAdapterAction::SetupPlayback { request, response } => {
                if !self.iphone_features.contains(&ControllerFeature::VideoPlayback) {
                    let _ = response.send(Err(RtspError::NotSupported));
                    return;
                }
                let tx = self.car_state.clone();
                self.tx_queue.push_back(
                    async move {
                        if source.retired() {
                            let _ = response.send(Err(RtspError::Closed));
                            return Ok(());
                        }
                        let result = tx.setup_playback(request).await;
                        // A playback-stream failure must not tear down CarPlay;
                        // report it to the phone and keep the main session alive.
                        if !source.retired() { let _ = response.send(result); }
                        Ok(())
                    }
                    .boxed(),
                );
            }
            TxAdapterAction::TeardownPlayback { stream_id, response } => {
                if !self.iphone_features.contains(&ControllerFeature::VideoPlayback) {
                    let _ = response.send(Err(RtspError::NotSupported));
                    return;
                }
                let tx = self.car_state.clone();
                self.tx_queue.push_back(
                    async move {
                        if source.retired() {
                            let _ = response.send(Err(RtspError::Closed));
                            return Ok(());
                        }
                        let result = tx.teardown_playback(stream_id).await;
                        if !source.retired() { let _ = response.send(result); }
                        Ok(())
                    }
                    .boxed(),
                );
            }
        }
    }

    pub fn on_peer_connected(&mut self, handle: AirPlayReceiverHandleRef) {
        self.revoke_airplay();
        debug!("iPhone: peer");

        self.phone_contact = None;
        self.iphone_peer.replace(IphonePeer {
            car_to_iphone_proxy: Default::default(),
            iphone: handle.clone(),
        });
        self.iphone_features.clear();
        if let Some(status) = self.status.as_ref() {
            status.clear_phone_negotiation();
        }
        self.overlay.set_iphone_peer(Some(handle.clone()));
        self.publish_status();
    }

    pub fn on_negotiate_features(&mut self, offered: &[ControllerFeature]) -> Vec<ControllerFeature> {
        let car_features = self.car_state.enabled_features();
        if offered.iter().any(|f| matches!(f, ControllerFeature::Invalid)) {
            catplay_carplay::unknown_protocol::record_key("airplay", "controller_feature", "unknown");
        }
        if car_features.iter().any(|f| matches!(f, ControllerFeature::Invalid)) {
            catplay_carplay::unknown_protocol::record_key("airplay", "controller_feature", "unknown");
        }
        let experimental = experimental_features_enabled();
        let car_info = self.car_state.info_cached();
        let mut enabled = negotiate_bridge_features(offered, car_features, car_info, experimental);
        self.video_profile.restrict_features(&mut enabled);
        // Phase 1 (#629): do not echo the viewAreas feature bit unless the dual gate is enabled.
        // Default off: nothing is advertised unless explicitly opted in.
        if !catplay_carplay::msg::view_area_declaration_enabled(false) {
            enabled.retain(|f| *f != ControllerFeature::ViewAreas);
        }

        info!(
            "Controller features enabled by the car: {car_features:?}, offered by iPhone: {offered:?}, experimental: {experimental}, enabled: {enabled:?}"
        );
        self.iphone_features = enabled.clone();
        if let Some(status) = self.status.as_ref() {
            status.alternate_supported(enabled.contains(&ControllerFeature::AltScreen));
            status.phone_negotiated(&enabled);
        }
        enabled
    }

    pub fn on_peer_disconnect(&mut self) {
        let had_source = self.phone_source.take().map(|source| source.retire()).is_some();
        if let Some(status) = self.status.as_ref() {
            status.phone_disconnected();
        }
        debug!("iPhone gone?");
        self.phone_contact = None;
        if let Some(peer) = self.iphone_peer.take() {
            // If iPhone happened to disconnect while we were proxying commands
            // treat this as a hard sanity error
            if !peer.car_to_iphone_proxy.is_empty() {
                // TODO: this should use recover_inflight
                // but for now there's no API to deconstruct FuturesOrdered into parts to access the tasks
                self.sanity_error(CarManagerError::IphoneDisconnectedDuringProxy);
            }
            warn!("modes.on_peer_disconnect()");
            self.modes.on_peer_disconnect();
        }
        self.iphone_features.clear();
        self.overlay.set_iphone_peer_screen(None);
        self.overlay.set_iphone_peer(None);

        if let Some(screen) = self.alt_screen.reset() {
            self.schedule_alt_screen_teardown(screen);
        }
        if had_source {
            // Serialize behind all old SETUP/command tasks. The main screen
            // stays connected for the overlay; its source/keyframe gate is
            // independently reset by the existing overlay manager.
            let tx = self.car_state.clone();
            let (done, completion) = oneshot::channel();
            self.pending_phone_drain = Some(completion);
            self.tx_queue.push_back(async move {
                // Playback-v2 stream 130 belongs to the disconnected phone.
                // Tear it down before admitting another phone so the next
                // stream-130 SETUP never sees StreamConflict.
                if let Err(err) = tx.teardown_playback(None).await {
                    warn!("Car playback TEARDOWN during phone disconnect failed: {err}");
                }
                tx.drain_teardown_queue().await?;
                done.send(()).map_err(|_| RtspError::Closed)
            }.boxed());
        }
        self.publish_status();
    }

    pub fn on_patch_info(&mut self, info: &mut InfoMessageResponse) {
        let car = self.car_state.clone();

        let info_patched = {
            let mut other = car.info_cached().clone();
            for response in [&*info, &other] {
                if response.extended_features.iter().any(|f| matches!(f, ExtendedFeature::Invalid)) {
                    catplay_carplay::unknown_protocol::record_key("airplay", "extended_feature", "unknown");
                }
                if response.limited_ui_elements.iter().any(|f| matches!(f, LimitedUIElement::Invalid)) {
                    catplay_carplay::unknown_protocol::record_key("airplay", "limited_ui_element", "unknown");
                }
            }
            info!("CarPlay info of the car: {other:?}");

            // Sync data based on car probe
            // Time-sensitive fields: modes, night_mode (best-effort initial sync)
            // Use cached info; protocol says /info could be called more than once, but that never happens in practice.
            let _ = filter_audio_sample_rates_observed(&mut info.audio_formats, &other.audio_formats, &other.audio_latencies);
            let info_clone = info.clone();

            if !self.iphone_features.contains(&ControllerFeature::AltScreen) {
                // Without altScreen only the main display can be driven. Advertising additional displays (e.g. an instrument cluster)
                // anyway makes the iPhone tear down the session right after RECORD.
                restrict_to_main_display(&mut other);
            }

            let oem_icon_visible = other.oem_icon_visible.to_bool();
            let hevc_info = proxied_hevc_info(&self.iphone_features, &other, info_clone.hevc_info.clone());
            let video_playback_info = proxied_video_playback_info(
                &self.iphone_features,
                &other,
                info_clone.video_playback_info.clone(),
            );
            let mut merged = InfoMessageResponse {
                hid_devices: other.hid_devices,
                hid_languages: other.hid_languages,
                right_hand_drive: other.right_hand_drive,

                night_mode: Some(self.night_mode.into()),
                modes: self.modes.modes_mut().serialize_to_info_request(),

                oem_icon: Some(PlistByteArray::from(CATPLAY_OEM_ICON_PNG.to_vec())),
                oem_icon_label: Some("CatPlay".into()),
                oem_icon_visible: oem_icon_visible.into(),
                oem_icons: vec![catplay_oem_icon()],

                manufacturer: other.manufacturer,
                model: other.model,
                displays: other.displays,

                audio_latencies: other.audio_latencies,
                features: other.features,
                hevc_info,
                video_playback_info,

                ..info_clone
            };
            // Phase 1 (#629): do not advertise view-area declaration unless the dual gate is enabled.
            if !catplay_carplay::msg::view_area_declaration_enabled(false) {
                for display in &mut merged.displays {
                    display.clear_view_area_declaration();
                }
            }
            merged
        };
        *info = info_patched;
        info!("CarPlay info returned to iPhone (merged): {info:?}");
    }

    fn on_iphone_command_owned(&mut self, command: &Command, response: oneshot::Sender<RtspResponse>, source: OutputLease) {
        // Received over Wi-Fi; blocks RX RTSP thread

        const TIMEOUT: Duration = Duration::from_secs(10);
        let command = command.clone();
        let car = self.car_state.clone();

        // A phone RequestUI with no URL is the user asking for the phone UI (for
        // example the CarPlay icon). Offer the native session home instead, but
        // only when the display and input can be owned safely. URL requests and
        // every other case keep the existing proxy path.
        if matches!(&command, Command::RequestUI(req) if req.url.is_none()) {
            if source.retired() {
                return;
            }
            if self.overlay.enter_session_home(self.modes.has_screen()) {
                info!("Phone RequestUI answered with the native session home");
                self.release_orphan_phone_contact();
                self.modes.mark_dirty();
                let _ = response.send(RtspResponse::new(None, HttpStatus::Ok));
                return;
            }
        }

        let proxy = match command.get_type() {
            CommandType::DuckAudio | CommandType::UnduckAudio | CommandType::HidSetInputMode | CommandType::RequestUI => true,
            command_type if command_type.is_playback() => self.iphone_features.contains(&ControllerFeature::VideoPlayback),
            CommandType::DisableBluetooth => {
                let command = command.clone();
                let adapter = self.bluetooth_adapter.clone();
                let source = source.clone();
                let task = spawn(async move {
                    if source.retired() { return; }
                    let Command::DisableBluetooth(cmd) = command else {
                        return;
                    };

                    if let Some((adapter, id)) = bluetooth_disconnect_target(&adapter, &cmd.device_id) {
                        warn!("Disconnecting BT peer {id} on {adapter}");
                        let _ = disconnect_peer(&adapter, id).await;
                    }
                });
                task.detach();
                true
            }
            _ => false,
        };

        if proxy {
            info!("Proxying iPhone command {command:?}");

            self.tx_queue.push_back(
                async move {
                    if source.retired() { return Ok(()); }
                    // Send command over USB; blocks with 10s timeout
                    let start = Instant::now();

                    let outcome = match car.send_command_noresp(&command, TIMEOUT) {
                        Ok(pending) => pending.await,
                        Err(err) => Err(err),
                    };
                    match outcome {
                        Ok(resp) => {
                            if command.get_type().is_playback() {
                                info!(
                                    "Car responded after {:?} with status {:?} (playback payload redacted)",
                                    Instant::now() - start,
                                    resp.status
                                );
                            } else {
                                info!("Car responded after {:?} with {resp:?}", Instant::now() - start);
                            }
                            if !source.retired() { let _ = response.send(resp); }
                            Ok(())
                        }
                        // A failure for a phone that was retired while in flight is
                        // not a car fault. It must not fail the selected phone's session.
                        Err(err) if source.retired() => {
                            warn!("Retired iPhone command failed after disconnect: {err}");
                            Ok(())
                        }
                        Err(err) => {
                            // Error is Closed/Timeout: critical to session's sanity
                            error!("Car did not respond to command {command:?}: {err}");
                            let _ = response.send(RtspResponse::new(None, HttpStatus::InternalServerError));
                            Err(err)
                        }
                    }
                }
                .boxed(),
            );
        } else {
            if command.get_type() != CommandType::ModesChanged {
                warn!("Ignored iPhone command type {}", command.get_type());
            }

            let _ = response.send(RtspResponse::new(None, HttpStatus::Ok));
        }
    }

    async fn dispatch_car_command(&mut self, mut cmd: CommandPending) {
        // A command directed at the mirror must not activate an unseen
        // normal menu, pairing dialog, or phone view during restoration.
        if !self.overlay.normal_screen_allowed() && matches!(cmd.command(), Command::HidSendReport(_) | Command::ForceKeyFrame(_)) {
            self.revoke_airplay();
            cmd.respond_ok();
            return;
        }
        // Received over USB; this function can run in background outside of RTSP TX thread
        // [starts synchronously, but the async task will run in background]
        // This is also latency-sensitive (like hid events) so it makes sense to have a few inflight commands at a time
        // in this direction (and that's implemented already)

        match self.iphone_peer.as_mut() {
            Some(_) => self.on_car_command_connected(cmd),
            None => self.on_car_command_unconnected(cmd).await,
        }
    }

    fn on_car_command_connected(&mut self, mut cmd: CommandPending) {
        let cmd_type = cmd.command().get_type();

        // While the native session home or its dashboard is on the display, car
        // input belongs to it and must never reach the phone.
        if self.overlay.captures_hid() {
            if let Command::HidSendReport(hid) = cmd.command() {
                let now = self.car_media_clock.encode_local(Instant::now()).0;
                let timestamp = hid
                    .timestamp
                    .filter(|t| now.wrapping_sub(*t) <= (2u64 << 32))
                    .map(|t| self.car_media_clock.decode_local(NtpU64(t)));
                let action = self.overlay.on_session_hid(&hid.uuid, hid.hid_report.as_ref(), timestamp);
                cmd.respond_ok();
                if let Some(action) = action {
                    self.on_session_action(action);
                }
                return;
            }
        }

        let peer = self.iphone_peer.as_mut().expect("iPhone peer missing");
        let phone = peer.iphone.clone();
        if let Command::HidSendReport(hid) = cmd.command()
            && self.overlay.touch_device_uuid() == Some(hid.uuid.as_str())
        {
            Self::track_phone_contact(&mut self.phone_contact, &hid.uuid, hid.hid_report.as_ref());
        }
        if let Command::HidSendReport(hid) = cmd.command_mut() {
            let car_media_clock = &mut self.car_media_clock;

            let decoded = hid
                .timestamp
                .map(|t| car_media_clock.decode_local(NtpU64(t)));
            if let Some(decoded) = decoded {
                debug!("HID event delta: {}", Pts(decoded));
            }
            let encoded = decoded.and_then(|t| phone.media_clock().encode_remote(t).map(|t| t.0));
            hid.timestamp = encoded;
        }

        if let Command::SetNightMode(mode) = cmd.command() {
            self.night_mode = mode.night_mode;
            self.overlay.set_night_mode(mode.night_mode);
        }

        if let Command::ChangeModes(cm) = cmd.command() {
            self.modes.on_peer_change_modes_start(cm);
        }

        #[derive(PartialEq, Eq)]
        enum ProxyType {
            None,
            Proxy,
            ProxyFastAck,
        }

        pub fn proxy_type(cmd: &Command) -> ProxyType {
            if cmd.get_type().is_playback() {
                return ProxyType::Proxy;
            }
            match cmd.get_type() {
                CommandType::ChangeModes
                | CommandType::ForceKeyFrame // TODO
                | CommandType::RequestSiri
                | CommandType::RequestUI
                | CommandType::SetNightMode
                | CommandType::SetLimitedUI
                | CommandType::ChangeMapZoomLevel => ProxyType::Proxy,
                // Some cars won't queue more than one HID command at a time, and waiting for iPhone's response
                // generates too much latency.
                CommandType::HidSendReport => ProxyType::ProxyFastAck,
                _ => ProxyType::None,
            }
        }

        let proxy = if cmd.command().get_type().is_playback() && !self.iphone_features.contains(&ControllerFeature::VideoPlayback) {
            ProxyType::None
        } else {
            proxy_type(cmd.command())
        };

        match proxy {
            ProxyType::None => {
                info!("Ignored car command type {cmd_type}");
                cmd.respond_ok();
            }
            ProxyType::Proxy | ProxyType::ProxyFastAck => {
                let fast_ack = proxy == ProxyType::ProxyFastAck;
                if fast_ack {
                    cmd.respond_ok();
                }

                let command = cmd.command().clone();
                let command0 = cmd.command().clone();
                ainfo!("Proxying car command {:?}", command0.clone());

                let task = CarToIphoneCommandTask::new(phone, cmd, command);
                peer.car_to_iphone_proxy.push_back(task);
            }
        }
    }

    /// Remembers whether the phone last saw a touch-down on a device. Only the
    /// 5-byte touch report (bit 0 = contact, then x and y) can leave contact open.
    /// The caller passes only reports from the negotiated touch device: a
    /// five-byte report from any other device is not a touch.
    fn track_phone_contact(contact: &mut Option<(String, [u8; 5])>, uuid: &str, report: &[u8]) {
        match <[u8; 5]>::try_from(report) {
            Ok(r) if r[0] & 1 != 0 => *contact = Some((uuid.to_owned(), r)),
            Ok(_) => {
                if contact.as_ref().is_some_and(|(u, _)| u == uuid) {
                    *contact = None;
                }
            }
            Err(_) => {}
        }
    }

    /// The native session took the display while the phone still holds a
    /// forwarded touch-down. The car's release will now be swallowed, so send
    /// the phone a release at the same point. Otherwise it keeps an orphan contact.
    fn release_orphan_phone_contact(&mut self) {
        let Some((uuid, mut report)) = self.phone_contact.take() else {
            return;
        };
        let Some(peer) = self.iphone_peer.as_ref() else {
            return;
        };
        report[0] &= !1;
        let timestamp = peer.iphone.media_clock().encode_remote(Instant::now()).map(|t| t.0);
        info!("Releasing forwarded touch contact before the session home takes input");
        peer.iphone.send_command_and_forget(Command::HidSendReport(CommandHidSendReport {
            hid_report: report.to_vec().into(),
            timestamp,
            uuid,
        }));
    }

    /// Acts on a choice made on the native session home. Resume needs nothing
    /// more here: the overlay has cleared and requests a decodable keyframe.
    fn on_session_action(&mut self, action: SessionAction) {
        match action {
            SessionAction::Resume => info!("Session home: resume CarPlay"),
            SessionAction::BackToCar => {
                info!("Session home: back to car");
                self.send_request_ui_to_car();
            }
        }
    }

    /// Hands the display back to the car by delivering the phone's original
    /// url-less RequestUI to the head unit, which the session home had
    /// answered locally. The phone is not sent anything, and neither is audio
    /// touched. Not verified on hardware.
    fn send_request_ui_to_car(&mut self) {
        let Some(source) = self.phone_source.clone() else {
            return;
        };
        let car = self.car_state.clone();
        let command = Command::RequestUI(CommandRequestUI { url: None });
        self.tx_queue.push_back(
            async move {
                if source.retired() {
                    return Ok(());
                }
                match car.send_command_noresp(&command, Duration::from_secs(10)) {
                    Ok(pending) => match pending.await {
                        Ok(_) => Ok(()),
                        Err(_) if source.retired() => Ok(()),
                        Err(err) => {
                            error!("Car did not respond to back-to-car RequestUI: {err}");
                            Err(err)
                        }
                    },
                    Err(err) => Err(err),
                }
            }
            .boxed(),
        );
    }

    async fn on_car_command_unconnected(&mut self, mut cmd: CommandPending) {
        match cmd.command() {
            Command::ChangeModes(v) => {
                // With no iPhone peer connected, we accept all requested mode changes (and adjust SETUP/TEARDOWN of screen soon after)
                // unless the request makes no sense, then we reject it.
                // Don't treat such rejection as a hard sanity error; let the car decide what it wants to do.
                info!("Attempting to accept car's ChangeModes as-is: {v:?}");
                let resp = self.modes.process_car_request(v);

                if resp.is_error() {
                    warn!("Rejecting car's ChangeModes: {v:?}");
                }

                sleep(Duration::from_millis(10)).await;

                if let Err(_err) = cmd.respond_plist(HttpStatus::Ok, resp) {
                    cmd.respond_err();
                }

                // Will immediately send modesChanged (because dirty flag is active)
            }
            Command::ForceKeyFrame(_) => {
                if self.modes.has_screen() {
                    self.overlay.force_keyframe();
                }
                cmd.respond_ok();
            }
            Command::HidSendReport(hid) => {
                let timestamp = if self.overlay.dashboard_enabled() {
                    let now = self.car_media_clock.encode_local(Instant::now()).0;
                    hid.timestamp
                        .filter(|t| now.wrapping_sub(*t) <= (2u64 << 32))
                        .map(|t| self.car_media_clock.decode_local(NtpU64(t)))
                } else {
                    None
                };
                if !self
                    .overlay
                    .on_dashboard_hid(&hid.uuid, hid.hid_report.as_ref(), timestamp, self.modes.has_screen())
                {
                    self.overlay.on_hid_interact();
                }
                cmd.respond_ok();
            }
            Command::SetNightMode(v) => {
                self.night_mode = v.night_mode;
                self.overlay.set_night_mode(v.night_mode);
                cmd.respond_ok();
            }
            Command::RequestUI(_) => {
                warn!("requestUI during overlay!");
                self.overlay.stop_preview(true);
                self.modes.request_ui();
                self.modes.mark_dirty();

                sleep(Duration::from_millis(100)).await;
                cmd.respond_ok();
            }
            _ => cmd.respond_ok(),
        };
    }
}

/// Negotiates bridge features from the phone offer, car enabled list and car
/// `/info` readiness, preserving allowlist order. Default off keeps the exact
/// pre-experimental `[AltScreen, ViewAreas]` behavior.
fn negotiate_bridge_features(
    offered: &[ControllerFeature],
    car_features: &[ControllerFeature],
    car_info: &InfoMessageResponse,
    experimental: bool,
) -> Vec<ControllerFeature> {
    let mut enabled = negotiate_proxied_features_with(offered, car_features, experimental);
    if experimental {
        let before = enabled.len();
        // Judge structures against the displays on_patch_info will actually relay.
        let mut relayed = car_info.clone();
        if !enabled.contains(&ControllerFeature::AltScreen) {
            restrict_to_main_display(&mut relayed);
        }
        enabled.retain(|feature| {
            !feature.is_experimental_proxied() || relayed.supports_experimental_feature(*feature)
        });
        if enabled.len() != before {
            info!(
                "Experimental features withheld because car /info lacks required structures: offered={offered:?} car_enabled={car_features:?} enabled={enabled:?}"
            );
        }
    }
    enabled
}

/// Forwards `hevcInfo` only while `Hevc` is actually negotiated towards the
/// phone. Presence without the feature (or feature without the key) fails the
/// iPhone `/info` validator.
fn proxied_hevc_info(
    enabled_features: &[ControllerFeature],
    car_info: &InfoMessageResponse,
    fallback: Option<HevcInfo>,
) -> Option<HevcInfo> {
    if enabled_features.contains(&ControllerFeature::Hevc) {
        car_info.hevc_info.clone()
    } else {
        fallback
    }
}

/// Forwards `/info videoPlaybackInfo` only while `VideoPlayback` is enabled.
/// Presence without the feature (or feature without the key) fails the iPhone
/// `/info` validator, so keep the pairing strict.
fn proxied_video_playback_info(
    enabled_features: &[ControllerFeature],
    car_info: &InfoMessageResponse,
    fallback: Option<Value>,
) -> Option<Value> {
    if enabled_features.contains(&ControllerFeature::VideoPlayback) {
        car_info.video_playback_info.clone()
    } else {
        fallback
    }
}

/// Keeps only the main display while preserving the car's complete HID list.
fn restrict_to_main_display(info: &mut InfoMessageResponse) {
    info.displays.truncate(1);
}

impl Drop for CarManager {
    fn drop(&mut self) {
        if let Some((source, _, _)) = self.pending_phone_admission.take() { source.retire(); }
        if let Some(source) = self.phone_source.take() { source.retire(); }
        self.revoke_airplay();
        // TODO ensure closed in all cases
        if let Some(phone) = self.iphone_peer.take() {
            phone
                .iphone
                .close(RtspError::UnexpectedState("TX proxy is closing".into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN_UUID: &str = "e5f7a68d-7b0f-4305-984b-974f677a150b";
    const CLUSTER_UUID: &str = "b7e6c5a0-2222-4000-8000-000000000002";

    fn display(uuid: &str) -> Display {
        Display {
            uuid: uuid.into(),
            ..Default::default()
        }
    }

    fn hid_device(name: &str, display_uuid: &str) -> HidDevice {
        HidDevice {
            name: name.into(),
            display_uuid: display_uuid.into(),
            ..Default::default()
        }
    }

    #[test]
    fn catplay_oem_icon_is_a_valid_104px_png() {
        let icon = catplay_oem_icon();
        assert_eq!((icon.width_pixels, icon.height_pixels), (CATPLAY_OEM_ICON_PX, CATPLAY_OEM_ICON_PX));
        assert!(icon.prerendered.to_bool());
        let png: &[u8] = icon.image_data.as_ref();
        assert!(png.len() <= 8192, "OEM icon exceeds 8 KiB bound: {}", png.len());
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), 104);
        assert_eq!(u32::from_be_bytes(png[20..24].try_into().unwrap()), 104);
    }

    #[test]
    fn restricting_to_main_display_preserves_hid_devices_on_other_displays() {
        let main_hid = hid_device("touch", MAIN_UUID);
        let synthetic_hid = hid_device("media keys", CLUSTER_UUID);
        let mut info = InfoMessageResponse {
            displays: vec![display(MAIN_UUID), display(CLUSTER_UUID)],
            hid_devices: vec![main_hid.clone(), synthetic_hid.clone()],
            ..Default::default()
        };

        restrict_to_main_display(&mut info);

        assert_eq!(info.displays, vec![display(MAIN_UUID)]);
        assert_eq!(info.hid_devices, vec![main_hid, synthetic_hid]);
    }

    #[test]
    fn restricting_a_single_display_preserves_all_hid_devices() {
        let main_hid = hid_device("touch", MAIN_UUID);
        let synthetic_hid = hid_device("media keys", CLUSTER_UUID);
        let mut info = InfoMessageResponse {
            displays: vec![display(MAIN_UUID)],
            hid_devices: vec![main_hid.clone(), synthetic_hid.clone()],
            ..Default::default()
        };

        restrict_to_main_display(&mut info);

        assert_eq!(info.displays, vec![display(MAIN_UUID)]);
        assert_eq!(info.hid_devices, vec![main_hid, synthetic_hid]);
    }

    #[test]
    fn experimental_negotiation_is_default_off_and_fails_closed_without_info_structures() {
        let offered = ControllerFeature::ALL;
        let car_features = ControllerFeature::ALL;

        assert_eq!(
            negotiate_bridge_features(&offered, &car_features, &InfoMessageResponse::default(), false),
            vec![ControllerFeature::AltScreen, ControllerFeature::ViewAreas]
        );
        // H264Level51 is token-only, so it is the only experimental feature
        // eligible when the car /info has no HEVC/corner-mask structures.
        assert_eq!(
            negotiate_bridge_features(&offered, &car_features, &InfoMessageResponse::default(), true),
            vec![
                ControllerFeature::AltScreen,
                ControllerFeature::ViewAreas,
                ControllerFeature::H264Level51,
            ]
        );
    }

    #[test]
    fn experimental_negotiation_requires_both_sides_and_ready_car_info() {
        let mut car_info = InfoMessageResponse {
            hevc_info: Some(Default::default()),
            video_playback_info: Some(Value::Dictionary(Default::default())),
            displays: vec![Display {
                corner_masks: Some(true.into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let offered = [
            ControllerFeature::AltScreen,
            ControllerFeature::H264Level51,
            ControllerFeature::Hevc,
            ControllerFeature::CornerMasks,
            ControllerFeature::VideoPlayback,
            ControllerFeature::MainBuffered,
        ];
        let car_features = [
            ControllerFeature::AltScreen,
            ControllerFeature::H264Level51,
            ControllerFeature::Hevc,
            ControllerFeature::CornerMasks,
            ControllerFeature::VideoPlayback,
            ControllerFeature::MainBuffered,
        ];
        let expected = vec![
            ControllerFeature::AltScreen,
            ControllerFeature::H264Level51,
            ControllerFeature::Hevc,
            ControllerFeature::CornerMasks,
            ControllerFeature::VideoPlayback,
        ];
        assert_eq!(negotiate_bridge_features(&offered, &car_features, &car_info, true), expected);
        // Same intersection when the phone did not offer one side.
        assert_eq!(
            negotiate_bridge_features(&[ControllerFeature::Hevc], &car_features, &car_info, true),
            vec![ControllerFeature::Hevc]
        );
        assert_eq!(
            negotiate_bridge_features(&offered, &[ControllerFeature::Hevc], &car_info, true),
            vec![ControllerFeature::Hevc]
        );
        // Missing hevcInfo/display cornerMasks/videoPlaybackInfo drops those
        // features even if both peers echoed their tokens.
        car_info.hevc_info = None;
        car_info.displays.clear();
        car_info.video_playback_info = None;
        assert_eq!(
            negotiate_bridge_features(&offered, &car_features, &car_info, true),
            vec![ControllerFeature::AltScreen, ControllerFeature::H264Level51]
        );
        // VideoPlayback alone still requires the car's /info capability dict.
        let playback = [ControllerFeature::VideoPlayback];
        assert!(negotiate_bridge_features(&playback, &playback, &car_info, true).is_empty());
        car_info.video_playback_info = Some(Value::Dictionary(Default::default()));
        assert_eq!(
            negotiate_bridge_features(&playback, &playback, &car_info, true),
            vec![ControllerFeature::VideoPlayback]
        );
        assert_eq!(
            negotiate_bridge_features(&playback, &playback, &car_info, false),
            Vec::<ControllerFeature>::new()
        );
    }

    #[test]
    fn video_playback_info_is_forwarded_only_while_video_playback_is_enabled() {
        let info_value = Value::Dictionary(Default::default());
        let car_info = InfoMessageResponse {
            video_playback_info: Some(info_value.clone()),
            ..Default::default()
        };
        assert_eq!(
            proxied_video_playback_info(&[ControllerFeature::AltScreen], &car_info, None),
            None
        );
        assert_eq!(
            proxied_video_playback_info(
                &[ControllerFeature::AltScreen, ControllerFeature::VideoPlayback],
                &car_info,
                None
            ),
            Some(info_value.clone())
        );
        assert_eq!(
            proxied_video_playback_info(
                &[ControllerFeature::VideoPlayback],
                &InfoMessageResponse::default(),
                None
            ),
            None,
            "missing car videoPlaybackInfo must not fabricate the key"
        );
    }

    #[test]
    fn corner_masks_are_judged_on_the_relayed_displays() {
        let car_info = InfoMessageResponse {
            displays: vec![
                Display::default(),
                Display {
                    corner_masks: Some(true.into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let main_only = [ControllerFeature::CornerMasks];
        assert!(negotiate_bridge_features(&main_only, &main_only, &car_info, true).is_empty());
        let both = [ControllerFeature::AltScreen, ControllerFeature::CornerMasks];
        assert_eq!(negotiate_bridge_features(&both, &both, &car_info, true), both.to_vec());
    }

    #[test]
    fn hevc_info_is_forwarded_only_while_hevc_is_enabled() {
        let car_info = InfoMessageResponse {
            hevc_info: Some(Default::default()),
            ..Default::default()
        };
        assert_eq!(
            proxied_hevc_info(&[ControllerFeature::AltScreen], &car_info, None),
            None
        );
        assert_eq!(
            proxied_hevc_info(&[ControllerFeature::AltScreen, ControllerFeature::Hevc], &car_info, None),
            Some(Default::default())
        );
        assert_eq!(
            proxied_hevc_info(
                &[ControllerFeature::Hevc],
                &InfoMessageResponse::default(),
                Some(Default::default())
            ),
            None,
            "missing car hevcInfo must not fabricate the key"
        );
    }
}

/// Translate a CarPlay DisableBluetooth request into a BlueZ target without touching BlueZ.
/// The adapter is supplied by the platform config, not assumed to be hci0.
fn bluetooth_disconnect_target(adapter: &str, device_id: &str) -> Option<(String, MacAddr6)> {
    MacAddr6::from_str(device_id)
        .ok()
        .map(|mac| (adapter.to_owned(), mac))
}

#[cfg(test)]
mod runtime_adapter_tests {
    use super::bluetooth_disconnect_target;

    #[test]
    fn disable_bluetooth_uses_configured_adapter() {
        let (adapter, mac) = bluetooth_disconnect_target("hci2", "12:34:56:78:9a:bc").unwrap();
        assert_eq!(adapter, "hci2");
        assert_eq!(mac.to_string(), "12:34:56:78:9A:BC");
    }

    #[test]
    fn invalid_bluetooth_peer_is_not_disconnected() {
        assert!(bluetooth_disconnect_target("hci2", "not a mac").is_none());
    }
}

#[cfg(test)]
#[path = "car_manager_airplay_tests.rs"]
mod airplay_transaction_tests;
