use catplay_tokio::{UdpSession, UdpSocketPeer};
use catplay_util::EventSleeper;
use log::debug;

use crate::rtsp_frame::RtspError;

#[derive(Default)]
pub struct RtcpSession {}

fn is_unknown_rtcp_packet_type(packet_type: u8) -> bool {
    !(200..=206).contains(&packet_type)
}

impl UdpSession for RtcpSession {
    type Error = RtspError;

    fn on_datagram(&mut self, data: &mut [u8], _peer: std::net::SocketAddr, _sink: &dyn UdpSocketPeer<Self>) -> Result<(), Self::Error> {
        let packet_type = data.get(1).copied();
        if let Some(packet_type) = packet_type
            && is_unknown_rtcp_packet_type(packet_type)
        {
            crate::unknown_protocol::record_id_with_bytes("rtp", "rtcp_packet_type", u64::from(packet_type), data);
        }
        debug!("Unsupported RTCP packet: len={} packet_type={packet_type:?}", data.len());

        Ok(())
    }
}

impl EventSleeper for RtcpSession {}

#[cfg(test)]
mod tests {
    use super::is_unknown_rtcp_packet_type;

    #[test]
    fn standard_rtcp_packet_types_are_not_unknown() {
        for packet_type in 200..=206 {
            assert!(
                !is_unknown_rtcp_packet_type(packet_type),
                "standard RTCP type {packet_type} must not be recorded as unknown"
            );
        }
        assert!(is_unknown_rtcp_packet_type(199));
        assert!(is_unknown_rtcp_packet_type(207));
        assert!(is_unknown_rtcp_packet_type(0));
    }
}
