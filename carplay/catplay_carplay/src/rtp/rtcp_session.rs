use catplay_tokio::{UdpSession, UdpSocketPeer};
use catplay_util::EventSleeper;
use log::debug;

use crate::rtsp_frame::RtspError;

#[derive(Default)]
pub struct RtcpSession {}

impl UdpSession for RtcpSession {
    type Error = RtspError;

    fn on_datagram(&mut self, data: &mut [u8], _peer: std::net::SocketAddr, _sink: &dyn UdpSocketPeer<Self>) -> Result<(), Self::Error> {
        let packet_type = data.get(1).copied();
        if let Some(packet_type) = packet_type {
            crate::unknown_protocol::record_id("rtp", "rtcp_packet_type", u64::from(packet_type));
        }
        debug!("Unsupported RTCP packet: len={} packet_type={packet_type:?}", data.len());

        Ok(())
    }
}

impl EventSleeper for RtcpSession {}
