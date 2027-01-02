use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use bytes::BytesMut;
use catplay_csm::decoder::{AsCsmPacket, CsmPacket, CsmPacketBox, CsmPacketId, CsmPacketRegistry};
use catplay_csm::msg::{
    AcceptCall, AccessoryAuthenticationSerialNumber, AccessoryBluetoothLowEnergyPairingData,
    AccessoryBluetoothLowEnergyPairingInformation, AccessoryWiFiConfigurationInformation, AuthenticationCertificate,
    AuthenticationResponse, AvailableDigitalCarKeys, BluetoothPairingAccessoryInformation, CallStateUpdate, CarPlayStartSession,
    CommunicationsUpdate, DestinationInformation, DeviceBluetoothLowEnergyPairingData, DeviceBluetoothLowEnergyPairingInformation,
    DeviceInformationUpdate, DeviceTransportIdentifierNotification, DeviceUUIDUpdate, EndCall, IdentificationInformation,
    IdentificationInformationUpdate, InitiateCall, ListUpdate, LocationInformation, MatchedDigitalCarKeys, MediaLibraryInformation,
    MediaLibraryUpdate, NowPlayingUpdate, OOBBTPairingLinkKeyInformation, PowerUpdate, RequestAuthenticationChallengeResponse,
    RouteGuidanceManeuverInformation, RouteGuidanceUpdate, VehicleStatusUpdate, WiFiInformation,
};
use catplay_iap2_link::{
    LinkEvent, LinkLayer, LinkStatus, PacketCoder, PacketFrame, PacketOrDetect,
    files::{FileTransferEvent, FileTransferOutgoingSource, FileTransferReserved},
};
use catplay_lingo::{
    link_layer::LinkLayer as LingoLinkLayer,
    wire::{Frame as LingoFrame, Outgoing},
};
use catplay_util::{AsyncShutdown, EventReconciler, EventSleeper, deadline_maybe, mpsc, notify::Notify, oneshot};
use log::{debug, trace, warn};

use crate::{
    CsmClient, CsmClientHandle, CsmClientHandleRef, CsmFileTransferEvent, CsmRemote, CsmSession, CsmSessionBox, CsmSessionError,
    CsmSessionResult, CsmSessionStatus, MAX_FILE_TRANSFER_BYTES,
};

/// Message IDs carrying private telemetry, personal metadata, device identifiers or
/// credentials (Wi-Fi passphrases, authentication responses and pairing keys).
fn private_packet_id(packet: &dyn CsmPacket) -> Option<u16> {
    let id = CsmPacketRegistry::static_registry().id_of(packet)?;
    matches!(
        id,
        NowPlayingUpdate::PACKET_ID
            | CallStateUpdate::PACKET_ID
            | PowerUpdate::PACKET_ID
            | CommunicationsUpdate::PACKET_ID
            | LocationInformation::PACKET_ID
            | RouteGuidanceUpdate::PACKET_ID
            | RouteGuidanceManeuverInformation::PACKET_ID
            | AccessoryWiFiConfigurationInformation::PACKET_ID
            | WiFiInformation::PACKET_ID
            | CarPlayStartSession::PACKET_ID
            | AuthenticationCertificate::PACKET_ID
            | AuthenticationResponse::PACKET_ID
            | AccessoryAuthenticationSerialNumber::PACKET_ID
            | RequestAuthenticationChallengeResponse::PACKET_ID
            | InitiateCall::PACKET_ID
            | AcceptCall::PACKET_ID
            | EndCall::PACKET_ID
            | OOBBTPairingLinkKeyInformation::PACKET_ID
            | BluetoothPairingAccessoryInformation::PACKET_ID
            | AccessoryBluetoothLowEnergyPairingInformation::PACKET_ID
            | DeviceBluetoothLowEnergyPairingInformation::PACKET_ID
            | DeviceBluetoothLowEnergyPairingData::PACKET_ID
            | AccessoryBluetoothLowEnergyPairingData::PACKET_ID
            | ListUpdate::PACKET_ID
            | DestinationInformation::PACKET_ID
            | MediaLibraryInformation::PACKET_ID
            | MediaLibraryUpdate::PACKET_ID
            | DeviceInformationUpdate::PACKET_ID
            | DeviceUUIDUpdate::PACKET_ID
            | DeviceTransportIdentifierNotification::PACKET_ID
            | IdentificationInformation::PACKET_ID
            | IdentificationInformationUpdate::PACKET_ID
            | AvailableDigitalCarKeys::PACKET_ID
            | MatchedDigitalCarKeys::PACKET_ID
            | VehicleStatusUpdate::PACKET_ID
    )
    .then_some(id)
}

fn link_packet_summary(packet: &PacketOrDetect) -> String {
    match packet {
        PacketOrDetect::Detect => "DETECT".into(),
        PacketOrDetect::Packet(packet) => format!(
            "iAP2 len={} ctl={} sid={} payload={} bytes",
            packet.header.length,
            packet.header.control.to_str(),
            packet.header.session_id,
            packet.payload.as_ref().map_or(0, Vec::len)
        ),
        PacketOrDetect::Legacy(body) => format!("iAP1 {} bytes", body.len()),
    }
}

/// Async Tokio-based client for iAP2.
#[derive(EventSleeper, EventReconciler)]
#[reconcile_error(CsmSessionError)]
#[reconcile_func(reconcile)]
#[sleep(deadline_maybe(self.deadline))]
#[allow(unused)]
pub struct AsyncClient {
    files: BTreeMap<u8, InflightFileTransfer>,
    status: Arc<Mutex<CsmSessionStatus>>,
    handle: CsmClientHandleRef,

    server: bool,
    remote: CsmRemote,
    link: Arc<Mutex<LinkLayer>>,
    lingo: Arc<Mutex<LingoLinkLayer>>,

    coder: PacketCoder,

    rx_buf: BytesMut,

    send: mpsc::UnboundedSender<(PacketFrame<Vec<u8>>, oneshot::Sender<()>)>,
    session: Box<dyn CsmSession>,

    had_init: bool,
    tx_counter: u64,

    #[reconcile_pop]
    error: Option<CsmSessionError>,
    #[sleep]
    notify: catplay_util::notify::Notify,

    deadline: Option<Duration>,

    #[sleep]
    link_events_rx: mpsc::UnboundedReceiver<LinkEvent>,

    #[cfg(test)]
    test_link_events_tx: mpsc::UnboundedSender<LinkEvent>,

    /// Oneshot acts here as a tx permit - until dropped by the remote end,
    /// no further iAP2 packets will be generated for the drain.
    #[sleep]
    pending_tx: Option<oneshot::PeekReceiver<()>>,
}

pub struct AsyncHandle {
    server: bool,
    remote: CsmRemote,
    notify: Notify,
    status: Arc<Mutex<CsmSessionStatus>>,
    link: Arc<Mutex<LinkLayer>>,
    lingo: Arc<Mutex<LingoLinkLayer>>,
}

impl CsmClientHandle for AsyncHandle {
    fn disconnect(&self) {
        // let mut link = self.link.lock().unwrap();
        // debug!("Disconnect was called on the handle");
        // link.close();
        // self.notify.notify_one();
    }

    fn is_server(&self) -> bool {
        self.server
    }

    fn is_closed(&self) -> bool {
        // let status = *self.link.lock().unwrap().status();
        // matches!(status, LinkStatus::Error(_))
        false
    }

    fn remote(&self) -> &CsmRemote {
        &self.remote
    }

    fn status(&self) -> CsmSessionStatus {
        self.status.lock().unwrap().clone()
    }

    fn is_downgrade(&self) -> bool {
        let status = *self.link.lock().unwrap().status();
        matches!(status, LinkStatus::Downgrade)
    }
    fn is_writable(&self) -> bool {
        // let status = *self.link.lock().unwrap().status();
        // matches!(status, LinkStatus::Writable)
        true
    }

    fn send(&self, packet: &dyn AsCsmPacket) -> CsmSessionResult<()> {
        // let mut link = self.link.lock().unwrap();
        let registry = CsmPacketRegistry::static_registry();
        let csm = packet.as_csm();
        // if let LinkStatus::Error(err) = link.status() {
        //     debug!("Rejecting CSM write because link is in error state: {err:?}");
        //     return Err((*err).into());
        // }

        match registry.encode(packet) {
            Ok(d) => {
                if let Some(id) = private_packet_id(csm) {
                    debug!("Writing private CSM id=0x{id:04x} bytes={}", d.len());
                } else {
                    #[cfg(debug_assertions)]
                    {
                        debug!("Writing CSM: -> {csm:?}");
                        trace!("Writing CSM {:?} bytes {:?}", csm, d);
                    }
                }
                self.link.lock().unwrap().csm().enqueue_tx(d);
            }
            Err(err) => {
                debug!("Rejecting write of unserializable CSM packet!: {err:?}");
                self.disconnect();
                return Err(crate::CsmSessionError::AttemptToSerializeUnknownPacket);
            }
        }

        self.notify.notify();
        Ok(())
    }

    fn send_all(&self, packets: &[CsmPacketBox]) -> CsmSessionResult<()> {
        for packet in packets.iter() {
            self.send(packet)?;
        }
        Ok(())
    }

    fn send_lingo(&self, outgoing: Outgoing) -> CsmSessionResult<()> {
        let mut link = self.link.lock().unwrap();
        if !link.is_downgrade() {
            return Err("iAP1 message requires a downgraded link".into());
        }
        let packet = self.lingo.lock().unwrap().send(outgoing)?;
        link.lingo().enqueue_tx(packet.encode_body()?);
        drop(link);
        self.notify.notify();
        Ok(())
    }

    fn finish_lingo_transaction(&self, id: u16) {
        self.lingo
            .lock()
            .unwrap()
            .transactions_mut()
            .finish_transaction(id);
    }

    fn pending_lingo_transaction_count(&self) -> Option<usize> {
        Some(self.lingo.lock().unwrap().transactions().pending_count())
    }

    fn send_file_reserve(&self) -> Option<u8> {
        self.link
            .lock()
            .unwrap()
            .files()
            .reserve_file_tx()
            .map(|t| t.0)
    }

    fn send_file(&self, file_id: u8, file_type: u16, setup_data: &[u8], source: Vec<u8>) {
        self.link.lock().unwrap().files().send_file(
            FileTransferReserved(file_id),
            file_type,
            setup_data,
            FileTransferOutgoingSource::VecData(source),
        );
        self.notify.notify();
    }
}

impl CsmClient for AsyncClient {
    fn status(&self) -> CsmSessionStatus {
        self.status.lock().unwrap().clone()
    }

    fn handle(&self) -> CsmClientHandleRef {
        self.handle.clone()
    }
}

impl AsyncShutdown for AsyncClient {}

#[derive(EventSleeper)]
pub struct AsyncClientDrain {
    #[sleep]
    receiver: mpsc::UnboundedReceiver<(PacketFrame<Vec<u8>>, oneshot::Sender<()>)>,
}

impl AsyncClientDrain {
    fn new(receiver: mpsc::UnboundedReceiver<(PacketFrame<Vec<u8>>, oneshot::Sender<()>)>) -> Self {
        Self { receiver }
    }

    pub fn take(&mut self) -> Option<PacketFrame<Vec<u8>>> {
        self.receiver.take().map(|(packet, _os)| packet)
    }
}

struct InflightFileTransfer {
    size: u64,
    file_type: u16,
    setup_data: Vec<u8>,
    data: Vec<u8>,
}

impl AsyncClient {
    pub fn new(server: bool, remote: CsmRemote, session: CsmSessionBox) -> (Self, AsyncClientDrain) {
        let (link_events_tx, link_events_rx) = mpsc::unbounded();
        #[cfg(test)]
        let test_link_events_tx = link_events_tx.clone();
        let notify = Notify::new();

        let link = Arc::new(Mutex::new(LinkLayer::new(server, move |ev| {
            let _ = link_events_tx.unbounded_send(ev);
        })));
        let lingo = Arc::new(Mutex::new(LingoLinkLayer::with_role(server)));

        let tx = mpsc::unbounded();

        let status = Arc::new(Mutex::new(Default::default()));
        let handle = Arc::new(AsyncHandle {
            server,
            remote,
            notify: notify.clone(),
            status: status.clone(),
            link: link.clone(),
            lingo: lingo.clone(),
        });

        (
            Self {
                status: status.clone(),
                handle,
                coder: PacketCoder::new(false),
                error: None,
                had_init: false,
                link,
                lingo,
                remote,
                server,
                session,
                rx_buf: BytesMut::new(),
                tx_counter: 0,
                send: tx.0,
                notify,
                deadline: None,
                link_events_rx,
                #[cfg(test)]
                test_link_events_tx,
                pending_tx: None,
                files: Default::default(),
            },
            AsyncClientDrain::new(tx.1),
        )
    }

    pub fn session_mut(&mut self) -> &dyn CsmSession {
        &mut self.session
    }

    /// Switch to iAP1 before the first iAP2 DETECT is transmitted.
    /// Call this immediately after construction, before reconciling the HID session.
    pub fn downgrade(&mut self) -> CsmSessionResult<()> {
        self.link.lock().unwrap().downgrade()?;
        self.notify.notify();
        Ok(())
    }

    pub fn read_frame_buf(&mut self, buf: &[u8]) {
        self.rx_buf.extend_from_slice(buf);

        while let Ok(Some(packet)) = self.coder.decode(&mut self.rx_buf) {
            #[cfg(debug_assertions)]
            debug!("Forwarding link packet to link handler: <- {}", link_packet_summary(&packet));
            self.link.lock().unwrap().read(packet);
            self.notify.notify();
        }
    }

    pub fn read_frame(&mut self, frame: &PacketFrame<Vec<u8>>) {
        self.read_frame_buf(frame.as_ref());
    }

    fn is_tx_allowed(&mut self) -> bool {
        match self.pending_tx.as_mut() {
            Some(v) => {
                if v.peek().is_some() {
                    self.pending_tx = None;
                    true
                } else {
                    false
                }
            }
            None => true,
        }
    }

    fn on_file_event(&mut self, id: u8, file: FileTransferEvent) -> Option<(u8, CsmFileTransferEvent)> {
        match file {
            FileTransferEvent::Setup {
                size,
                file_type,
                setup_data,
            } => {
                if size > MAX_FILE_TRANSFER_BYTES as u64 {
                    // Reject before allocating anything; cancel the incoming
                    // transfer at the link layer and keep the iAP2 session up.
                    self.files.remove(&id);
                    self.link.lock().unwrap().files().cancel_incoming(id);
                    warn!(
                        "Rejected oversized file transfer @ {id}: {size} bytes exceeds {MAX_FILE_TRANSFER_BYTES}"
                    );
                    return None;
                }

                // In unexpected case we already have an inflight transfer at that id, override it.
                self.files.insert(
                    id,
                    InflightFileTransfer {
                        size,
                        file_type,
                        setup_data: setup_data.clone(),
                        data: Vec::with_capacity(size as _),
                    },
                );

                Some((
                    id,
                    CsmFileTransferEvent::Offer {
                        size,
                        file_type,
                        setup_data,
                    },
                ))
            }
            FileTransferEvent::Data { data, is_final_chunk } => {
                let mut complete = false;
                if let Some(transfer) = self.files.get_mut(&id) {
                    let missing = transfer.size.saturating_sub(transfer.data.len() as _);
                    let missing_chunk_size = missing.min(data.len() as _) as usize;
                    let missing_chunk = &data[0..missing_chunk_size];
                    transfer.data.extend_from_slice(missing_chunk);

                    if missing == 0 || is_final_chunk {
                        // Transfer complete
                        complete = true;
                    }
                }

                match complete {
                    true => {
                        let transfer = self.files.remove(&id).unwrap();
                        Some((
                            id,
                            CsmFileTransferEvent::Completed {
                                size: transfer.data.len() as _,
                                data: transfer.data,
                                file_type: transfer.file_type,
                                setup_data: transfer.setup_data,
                            },
                        ))
                    }
                    false => None,
                }
            }
            FileTransferEvent::Cancel => {
                // Mark transfer as failed
                match self.files.remove(&id).is_some() {
                    true => Some((id, CsmFileTransferEvent::Cancelled {})),
                    false => None,
                }
            }
            _ => None,
        }
    }

    async fn reconcile(&mut self) -> CsmSessionResult<bool> {
        let mut produced_events: bool = false;

        if let Some(p) = { self.link_events_rx.take() } {
            produced_events = true;
            match p {
                LinkEvent::ReadLegacy(body) => {
                    let received = {
                        let mut lingo = self.lingo.lock().unwrap();
                        match lingo.on_frame(&LingoFrame { body: &body }) {
                            Ok(packet) => {
                                let pending = packet
                                    .transaction_id
                                    .and_then(|id| lingo.transactions().pending_command(id));
                                Some((packet, pending))
                            }
                            Err(error) => {
                                warn!("Undecoded iAP1 body {body:02x?}: {error}");
                                None
                            }
                        }
                    };
                    if let Some((packet, pending)) = received {
                        trace!("Received iAP1 message: {:?}", packet.message);
                        self.session
                            .on_legacy_message(packet.message, packet.transaction_id, pending, self.handle.clone())
                            .await?;
                    }
                }
                LinkEvent::ReadCsm(value) => {
                    let registry = CsmPacketRegistry::static_registry();
                    let Some(pkt) = registry.decode(&value) else {
                        debug!("Received undecodable CSM payload bytes={}", value.len());
                        return Err(CsmSessionError::ReceivedCorruptedCsmPayload);
                    };

                    if let Some(id) = private_packet_id(pkt.as_ref()) {
                        debug!("Received private CSM id=0x{id:04x} bytes={}", value.len());
                    } else {
                        trace!("Received CSM bytes: {value:?}");
                        #[cfg(debug_assertions)]
                        debug!("Received CSM: <- {pkt:?}");
                    }
                    self.session.respond(pkt, self.handle.clone()).await?;
                }
                LinkEvent::Write(packet) => {
                    #[cfg(debug_assertions)]
                    trace!("Forwarding link packet from link handler: -> {}", link_packet_summary(&packet));

                    let mut b = BytesMut::new();
                    self.coder.encode(packet, &mut b)?;

                    let (os_tx, os_rx) = oneshot::channel();
                    let frame = PacketFrame::new(Some(self.tx_counter), b.into());
                    if self.send.unbounded_send((frame, os_tx)).is_err() {
                        return Err(CsmSessionError::DrainClosed)?;
                    };
                    self.pending_tx.replace(os_rx);

                    self.tx_counter += 1;
                }
                LinkEvent::Status(link_status) => {
                    debug!("New link status: {link_status:?}");
                    *self.status.lock().unwrap() = link_status.into();
                    match link_status {
                        LinkStatus::Writable | LinkStatus::Downgrade if !self.had_init => {
                            self.had_init = true;
                            debug!("Session starting in {link_status:?} mode");
                            self.session.start(self.handle.clone()).await?;
                        }
                        LinkStatus::Error(err) => {
                            debug!("Observed link error: {err:?}");
                            return Err(CsmSessionError::Link(err));
                        }
                        _ => {}
                    }

                    self.notify.notify();
                }
                LinkEvent::FileTransfer(id, file) => {
                    trace!("File event @ {id}: {file:?}");
                    if let Some((id, local_event)) = self.on_file_event(id, file) {
                        match &local_event {
                            CsmFileTransferEvent::Offer {
                                size,
                                file_type,
                                setup_data,
                            } => debug!(
                                "File offer @ {id}: size={size} file_type={file_type} setup_data_len={}",
                                setup_data.len()
                            ),
                            CsmFileTransferEvent::Completed { size, file_type, .. } => {
                                debug!("File completed @ {id}: size={size} file_type={file_type}")
                            }
                            CsmFileTransferEvent::Cancelled => debug!("File cancelled @ {id}"),
                        }
                        self.session
                            .on_file_event(id, local_event, self.handle.clone())
                            .await?;
                    }
                }
            }
        }

        let allows_tx = self.is_tx_allowed();

        let mut link = self.link.lock().unwrap();
        let may_have_more = link.reconcile(usize::from(allows_tx));

        // If the session is in final state, return that as an error here.
        if let CsmSessionStatus::Error(err) = self.status.lock().unwrap().clone() {
            return Err(err);
        }

        // Don't schedule wake up for retransmissions if we can't transmit, to prevent infinite CPU spin
        self.deadline = link.sleep().filter(|_| allows_tx);
        Ok(produced_events || (allows_tx && may_have_more))
    }
}

impl Drop for AsyncClient {
    fn drop(&mut self) {
        debug!("AsyncClient was dropped!");
        self.handle.disconnect();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use catplay_csm::msg::{
        AccessoryWiFiConfigurationInformation, AccessoryWiFiConfigurationSecurityType, CommunicationsUpdate, InitiateCall,
        InitiateCallService, InitiateCallType, LocationInformation, PowerUpdate, RouteGuidanceManeuverInformation,
        RouteGuidanceUpdate,
    };

    use super::*;
    use crate::CsmSessionCallbacks;

    struct LogCapture;

    static CAPTURED_LOGS: Mutex<Vec<String>> = Mutex::new(Vec::new());

    impl log::Log for LogCapture {
        fn enabled(&self, _metadata: &log::Metadata) -> bool {
            true
        }

        fn log(&self, record: &log::Record) {
            CAPTURED_LOGS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(record.args().to_string());
        }

        fn flush(&self) {}
    }

    fn encoded_csm(packet: &dyn AsCsmPacket) -> Vec<u8> {
        CsmPacketRegistry::static_registry().encode(packet).expect("encode")
    }

    fn assert_not_logged(secrets: &[&str]) {
        let logs = CAPTURED_LOGS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for secret in secrets {
            assert!(
                !logs.iter().any(|line| line.contains(secret)),
                "private value leaked to logs: {secret}"
            );
        }
    }

    #[tokio::test]
    async fn private_telemetry_never_logs_payload_contents() {
        let _ = log::set_boxed_logger(Box::new(LogCapture));
        log::set_max_level(log::LevelFilter::Trace);

        let received = Arc::new(Mutex::new(Vec::new()));
        let received_clone = received.clone();
        let session = CsmSessionCallbacks::new(
            async |_handle| Ok(()),
            move |packet, _handle| {
                let received = received_clone.clone();
                async move {
                    received.lock().unwrap().push(packet);
                    Ok(())
                }
            },
        );
        let (mut client, _drain) = AsyncClient::new(false, CsmRemote::airplay(), Box::new(session));

        let comms = CommunicationsUpdate {
            carrier_name: Some("Synthetic Secret Carrier".into()),
            ..Default::default()
        };
        let location = LocationInformation {
            nmea_sentence: vec!["$GPGGA,123519,4807.038,N,01131.000,E,1,08,0.9,545.4,M,46.9,M,,*43".into()],
        };
        let route = RouteGuidanceUpdate {
            current_road_name: Some("Synthetic Secret Road".into()),
            destination_name: Some("Synthetic Secret Destination".into()),
            ..Default::default()
        };
        let maneuver = RouteGuidanceManeuverInformation {
            index: 1,
            maneuver_description: Some("Synthetic Secret Maneuver".into()),
            ..Default::default()
        };
        let power = PowerUpdate {
            battery_charge_level: Some(42),
            ..Default::default()
        };

        let packets = [
            CsmPacketBox::from(comms),
            CsmPacketBox::from(location),
            CsmPacketBox::from(route),
            CsmPacketBox::from(maneuver),
            CsmPacketBox::from(power),
        ];
        for packet in &packets {
            let bytes = encoded_csm(packet);
            client.test_link_events_tx.unbounded_send(LinkEvent::ReadCsm(bytes)).unwrap();
        }
        for _ in 0..64 {
            catplay_util::EventSleeper::sleep(&mut client.link_events_rx).await;
            client.reconcile().await.expect("reconcile packet");
            if received.lock().unwrap().len() == packets.len() {
                break;
            }
        }
        for packet in &packets {
            client.handle().send(packet).expect("send packet");
        }
        tokio::task::yield_now().await;

        assert_eq!(received.lock().unwrap().len(), 5);
        assert!(
            CAPTURED_LOGS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|line| line.contains("Received private CSM id=")),
            "expected redacted private metadata log"
        );
        assert_not_logged(&[
            "Synthetic Secret Carrier",
            "4807.038",
            "Synthetic Secret Road",
            "Synthetic Secret Destination",
            "Synthetic Secret Maneuver",
        ]);
    }

    #[tokio::test]
    async fn oversized_file_offer_is_rejected_before_allocation_without_breaking_session() {
        let session = CsmSessionCallbacks::new(async |_handle| Ok(()), async |_packet, _handle| Ok(()));
        let (mut client, _drain) = AsyncClient::new(false, CsmRemote::airplay(), Box::new(session));

        for size in [MAX_FILE_TRANSFER_BYTES as u64 + 1, u64::MAX] {
            let event = FileTransferEvent::Setup {
                size,
                file_type: 0x1234,
                setup_data: vec![0xaa, 0xbb],
            };
            assert!(client.on_file_event(129, event).is_none());
            assert!(!client.files.contains_key(&129), "oversized offer must not allocate");
        }

        // Data for a rejected transfer is dropped without ever being buffered.
        let data = FileTransferEvent::Data {
            data: vec![0xff; 32],
            is_final_chunk: true,
        };
        assert!(client.on_file_event(129, data).is_none());
        assert!(client.files.is_empty());

        // The session still accepts a normal transfer at the exact cap boundary.
        let offer = client
            .on_file_event(
                130,
                FileTransferEvent::Setup {
                    size: MAX_FILE_TRANSFER_BYTES as u64,
                    file_type: 0x1234,
                    setup_data: Vec::new(),
                },
            )
            .expect("bounded offer accepted");
        assert!(matches!(offer.1, CsmFileTransferEvent::Offer { .. }));
        let bytes = vec![0x42; MAX_FILE_TRANSFER_BYTES];
        let completed = client
            .on_file_event(
                130,
                FileTransferEvent::Data {
                    data: bytes.clone(),
                    is_final_chunk: true,
                },
            )
            .expect("completion");
        match completed.1 {
            CsmFileTransferEvent::Completed { data, size, .. } => {
                assert_eq!(data, bytes);
                assert_eq!(size, MAX_FILE_TRANSFER_BYTES as u64);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(client.files.is_empty());
    }

    #[test]
    fn file_transfer_debug_redacts_payload_bytes() {
        let setup = FileTransferEvent::Setup {
            size: 4,
            file_type: 1,
            setup_data: vec![0xde, 0xad, 0xbe, 0xef],
        };
        let data = FileTransferEvent::Data {
            data: vec![0xde, 0xad, 0xbe, 0xef],
            is_final_chunk: true,
        };
        for debug in [format!("{setup:?}"), format!("{data:?}")] {
            assert!(!debug.contains("222"), "{debug}");
            assert!(!debug.contains("173"), "{debug}");
            assert!(!debug.contains("190"), "{debug}");
            assert!(!debug.contains("239"), "{debug}");
        }
        let completed = CsmFileTransferEvent::Completed {
            data: vec![0xde, 0xad, 0xbe, 0xef],
            size: 4,
            file_type: 1,
            setup_data: Vec::new(),
        };
        let debug = format!("{completed:?}");
        assert!(!debug.contains("222"), "{debug}");
        assert!(debug.contains("data_len: 4"), "{debug}");
    }

    #[tokio::test]
    async fn outbound_wifi_configuration_never_logs_credentials() {
        let _ = log::set_boxed_logger(Box::new(LogCapture));
        log::set_max_level(log::LevelFilter::Trace);

        let session = CsmSessionCallbacks::new(async |_handle| Ok(()), async |_packet, _handle| Ok(()));
        let (client, _drain) = AsyncClient::new(true, CsmRemote::airplay(), Box::new(session));

        let wifi = AccessoryWiFiConfigurationInformation {
            wifi_ssid: "Synthetic Secret Wi-Fi SSID".into(),
            passphrase: Some("Synthetic Secret Wi-Fi Passphrase".into()),
            security_type: Some(AccessoryWiFiConfigurationSecurityType::Wpa2PersonalWpa3PersonalTransitionMode),
            channel: Some(6),
        };
        client.handle().send(&wifi).expect("send wifi configuration");
        tokio::task::yield_now().await;

        let saw_redacted = CAPTURED_LOGS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|line| line.contains("Writing private CSM id=0x5703"));
        assert!(saw_redacted, "expected redacted Wi-Fi configuration log");
        assert_not_logged(&["Synthetic Secret Wi-Fi SSID", "Synthetic Secret Wi-Fi Passphrase"]);
    }

    #[tokio::test]
    async fn outbound_initiate_call_never_logs_dialled_number() {
        let _ = log::set_boxed_logger(Box::new(LogCapture));
        log::set_max_level(log::LevelFilter::Trace);

        let session = CsmSessionCallbacks::new(async |_handle| Ok(()), async |_packet, _handle| Ok(()));
        let (client, _drain) = AsyncClient::new(true, CsmRemote::airplay(), Box::new(session));

        let initiate = InitiateCall {
            type_: InitiateCallType::Destination,
            destination_id: Some("+15551234567".into()),
            service: Some(InitiateCallService::Telephony),
            address_book_id: Some("Synthetic Secret Address Book".into()),
        };
        client.handle().send(&initiate).expect("send initiate call");
        tokio::task::yield_now().await;

        let saw_redacted = CAPTURED_LOGS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|line| line.contains("Writing private CSM id=0x415a"));
        assert!(saw_redacted, "expected redacted InitiateCall log");
        assert_not_logged(&["+15551234567", "Synthetic Secret Address Book"]);
    }
}
