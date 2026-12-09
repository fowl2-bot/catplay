use std::{fmt, time::Instant};

// location module is used by tests and future source wiring

use async_trait::async_trait;
use catplay_iap2_client::{CsmClientHandleRef, CsmFileTransferEvent, CsmSession, CsmSessionResult, tokio::ClientSessionHelper};
use catplay_mfi::MfiDeficeRef;
use catplay_util::mpsc;
use log::{debug, info, warn};
use macaddr::MacAddr6;

// Fixed handshake events only, never packet debug representations.
fn handshake_trace(stage: &str) {
    if std::env::var_os("CATPLAY_BT_DIAGNOSTICS").is_some_and(|v| v == "1") {
        eprintln!("IAP2_PHASE={stage}");
    }
}

use catplay_csm::{
    decoder::{CsmFlag, CsmPacketBox, CsmPacketId},
    msg::*,
};

/// A CSM session to connect with iPhone's iAP2 over USB, Bluetooth(Wi-Fi details advertisement only), or AirPlay RTSP transports.
pub struct CarPlayServerSession {
    mfi: Option<MfiDeficeRef>,
    identity: CarPlaySessionIdentity,
    start: Instant,

    id: IdentificationInformation,
    identification_retried: bool,
    wifi: Option<AccessoryWiFiConfigurationInformation>,

    now_playing: Option<NowPlayingUpdate>,
    now_playing_summary: NowPlayingSummary,
    now_playing_next_cover_art: Option<u8>,
    cover_art_transfer_start: Option<Instant>,

    gps_sub: bool,
    gps_wants_gpgga: bool,
    gps_wants_gprmc: bool,

    events_rx: mpsc::UnboundedReceiver<CarPlayServerSessionEventRx>,
    events_tx: mpsc::UnboundedSender<CarPlayServerSessionEventTx>,
}

#[derive(Debug, Clone)]
pub struct CarPlaySessionIdentity {
    pub name: String,             //  "MB Infotainment"
    pub model_identifier: String, // "MB_B-H-3"
    pub manufacturer: String,     // "Mercedes-Benz"
    pub serial_number: String,
    pub firmware_version: String,
    pub hardware_version: String,
    pub display_name: String, //  "MB Infotainment 29172"

    // USB transport (value should be 1; 1st interface on the gadget)
    pub ncm_iface: Option<u8>,

    // Wireless transport
    pub bt_mac: Option<MacAddr6>,
    pub wifi_ssid: Option<String>,
    pub wifi_passphrase: Option<String>,
    pub wifi_is_wpa: bool,
    pub wifi_channel: Option<u8>,

    /// Whether current session will be USB or Bluetooth/AirPlay one; some operations are illegal depending on the mode and will kill the connection.
    pub is_usb_transport: bool,

    /// Set only when a permitted source is connected to the session event channel.
    pub has_gps: bool,

    /// Whether NowPlaying should be subscribed; useless for a temporary Bluetooth connection during CarPlay pairing.
    pub wants_now_playing: bool,
}

impl Default for CarPlaySessionIdentity {
    fn default() -> Self {
        Self {
            name: "CatPlay".into(),
            model_identifier: "CatPlay".into(),
            manufacturer: "CatPlay".into(),
            serial_number: "123456789".into(),
            firmware_version: "1.0".into(),
            hardware_version: "1.0".into(),
            display_name: "CatPlay HU".into(),
            ncm_iface: None,
            bt_mac: None,
            wifi_ssid: None,
            wifi_passphrase: None,
            wifi_is_wpa: true,
            wifi_channel: None,
            is_usb_transport: false,
            has_gps: false,
            wants_now_playing: false,
        }
    }
}

#[allow(clippy::large_enum_variant)]
pub enum CarPlayServerSessionEventTx {
    /// iPhone requests regular GPS updates.
    StartLocationInformation(StartLocationInformation),
    /// iPhone no longer needs regular GPS updates.
    StopLocationInformat(StopLocationInformation),

    /// Current status of NowPlaying; deltas are already automatically merged for convenience.
    NowPlayingMerged(NowPlayingUpdate),
    /// Transfer of new cover art was started.
    ///
    /// User can decide if the previous cover art should be shown temporarly or a placeholder should be shown instead.
    CoverArtInvalidated,
    /// Transfer of cover art has failed(for example, the size was insane).
    /// No automatic retries are expected until the current track changes.
    CoverArtFailure,
    /// JPEG data of latest cover art.
    ///
    /// Empty buffer may mean "no cover art available" or that it's being fetched from the internet and a real one will follow.
    CoverArt(Vec<u8>),
}

pub enum CarPlayServerSessionEventRx {
    /// Feed GPS GPRMC data.
    FeedGpsGprmc(GPRMCDataStatusValuesNotification),
    /// Feed GPS NMEA data.
    FeedGpsNmea(LocationInformation),
}

#[derive(Default, Eq, PartialEq)]
struct NowPlayingSummary {
    title: Option<String>,
    artists: Option<String>,
    album: Option<String>,
}

impl NowPlayingSummary {
    fn from_update(update: &NowPlayingUpdate) -> Self {
        let Some(media_item) = &update.media_item_attributes else {
            return Self::default();
        };

        Self {
            title: media_item.media_item_title.clone(),
            artists: media_item.media_item_artist.clone(),
            album: media_item.media_item_album_title.clone(),
        }
    }
}

impl fmt::Display for NowPlayingSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let title = self.title.as_deref().filter(|s| !s.is_empty());
        let artists = self.artists.as_deref().filter(|s| !s.is_empty());
        let album = self.album.as_deref().filter(|s| !s.is_empty());

        match (title, artists, album) {
            (Some(title), Some(artists), Some(album)) => write!(f, "{title} - {artists} ({album})"),
            (Some(title), Some(artists), None) => write!(f, "{title} - {artists}"),
            (Some(title), None, Some(album)) => write!(f, "{title} ({album})"),
            (Some(title), None, None) => f.write_str(title),
            (None, Some(artists), Some(album)) => write!(f, "{artists} ({album})"),
            (None, Some(artists), None) => f.write_str(artists),
            (None, None, Some(album)) => f.write_str(album),
            (None, None, None) => f.write_str("<unknown>"),
        }
    }
}

impl CarPlayServerSession {
    fn publish(&mut self, event: CarPlayServerSessionEventTx) {
        let _ = self.events_tx.unbounded_send(event);
    }

    fn gps_request_accepts_sentence(start: &StartLocationInformation, is_gpgga: bool) -> bool {
        let requested = if is_gpgga {
            start.global_positioning_system_fix_data
        } else {
            start.recommended_minimum_specific_gps_transit_data
        };
        requested == CsmFlag::Yes
    }

    pub fn on_event(&mut self, ev: CarPlayServerSessionEventRx, _handle: CsmClientHandleRef) {
        match ev {
            CarPlayServerSessionEventRx::FeedGpsGprmc(packet) => {
                if self.gps_sub && self.gps_wants_gprmc {
                    if let Err(err) = _handle.send(&packet) {
                        warn!("Failed to forward GPRMC iAP2 GPS update: {err}");
                    }
                } else {
                    warn!("Ignoring GPRMC because GPS sub is inactive or not requested");
                }
            }
            CarPlayServerSessionEventRx::FeedGpsNmea(packet) => {
                if packet.nmea_sentence.is_empty() {
                    warn!("Ignoring empty NMEA GPS update");
                    return;
                }
                // A LocationInformation packet may aggregate several NMEA sentences.
                // Filter per sentence so requested types are still delivered even when
                // unrequested or invalid sentences share the same packet, while never
                // forwarding a sentence type the subscription did not ask for.
                let mut accepted = Vec::with_capacity(packet.nmea_sentence.len());
                for sentence in &packet.nmea_sentence {
                    let sentence: &str = sentence.trim();
                    match crate::location::validate_nmea_sentence(sentence) {
                        Ok("GPGGA") if self.gps_wants_gpgga => accepted.push(sentence.to_string()),
                        Ok("GPRMC") if self.gps_wants_gprmc => accepted.push(sentence.to_string()),
                        // Valid supported sentence, but not requested by this subscription.
                        Ok("GPGGA") | Ok("GPRMC") => {}
                        Ok(_) => {
                            warn!("Ignoring unsupported NMEA GPS sentence type");
                        }
                        Err(_) => {
                            warn!("Ignoring invalid NMEA GPS sentence");
                        }
                    }
                }
                if accepted.is_empty() {
                    warn!("Ignoring NMEA because GPS sub is inactive or sentence not requested");
                    return;
                }
                if self.gps_sub {
                    let filtered = LocationInformation { nmea_sentence: accepted };
                    if let Err(err) = _handle.send(&filtered) {
                        warn!("Failed to forward NMEA iAP2 GPS update: {err}");
                    }
                } else {
                    warn!("Ignoring NMEA because GPS sub is inactive");
                }
            }
        }
    }

    pub fn on_now_playing(&mut self, np: NowPlayingUpdate) {
        if self.now_playing.is_none() {
            self.now_playing.replace(np);
        } else {
            if let Some(Some(artwork_file_transfer_id)) = np
                .media_item_attributes
                .as_ref()
                .map(|m| m.media_item_artwork_file_transfer_identifier)
                && Some(artwork_file_transfer_id) != self.now_playing_next_cover_art
            {
                info!("Cover art invalidated; waiting for transfer ID {artwork_file_transfer_id}");
                self.publish(CarPlayServerSessionEventTx::CoverArtInvalidated);

                self.now_playing_next_cover_art
                    .replace(artwork_file_transfer_id);
                self.cover_art_transfer_start.replace(Instant::now());
            }

            let latest = self.now_playing.as_mut().unwrap();
            latest.deep_merge(np);
            debug!("Now playing: {latest:?}");
        }

        if let Some(now_playing) = &self.now_playing {
            let summary = NowPlayingSummary::from_update(now_playing);
            if summary != self.now_playing_summary {
                info!("Now playing summary: {summary}");
                self.now_playing_summary = summary;
            }
        }

        self.publish(CarPlayServerSessionEventTx::NowPlayingMerged(self.now_playing.clone().unwrap()));
    }

    pub fn new(
        mfi: Option<MfiDeficeRef>,
        identity: CarPlaySessionIdentity,
    ) -> (
        Self,
        mpsc::UnboundedSender<CarPlayServerSessionEventRx>,
        mpsc::UnboundedReceiver<CarPlayServerSessionEventTx>,
    ) {
        let (events_tx0, events_rx0) = mpsc::unbounded();
        let (events_tx1, events_rx1) = mpsc::unbounded();

        (
            Self {
                mfi,
                start: Instant::now(),
                id: Self::id(&identity),
                identification_retried: false,
                wifi: Self::wifi(&identity),
                identity,
                now_playing: None,
                now_playing_summary: NowPlayingSummary::default(),
                now_playing_next_cover_art: None,
                cover_art_transfer_start: None,
                events_rx: events_rx0,
                events_tx: events_tx1,
                gps_sub: false,
                gps_wants_gpgga: false,
                gps_wants_gprmc: false,
            },
            events_tx0,
            events_rx1,
        )
    }

    pub fn id(identity: &CarPlaySessionIdentity) -> IdentificationInformation {
        let mut id = IdentificationInformation {
            name: Some(identity.name.clone()),
            model_identifier: Some(identity.model_identifier.clone()),
            manufacturer: Some(identity.manufacturer.clone()),
            serial_number: Some(identity.serial_number.clone()),
            firmware_version: Some(identity.firmware_version.clone()),
            hardware_version: Some(identity.hardware_version.clone()),
            ..IdentificationInformation::default()
        };

        fn flatten_wants(groups: &[(bool, &[u16])]) -> Vec<u16> {
            let len = groups
                .iter()
                .filter_map(|(want, ids)| want.then_some(ids.len()))
                .sum();
            let mut out = Vec::with_capacity(len);
            for (want, ids) in groups {
                if *want {
                    out.extend_from_slice(ids);
                }
            }
            out
        }

        let wants_tx = [
            (
                true,
                &[
                    StartNowPlayingUpdates::PACKET_ID,
                    StopNowPlayingUpdates::PACKET_ID,
                    SetNowPlayingInformation::PACKET_ID,
                    StartCallStateUpdates::PACKET_ID,
                    StopCallStateUpdates::PACKET_ID,
                    InitiateCall::PACKET_ID,
                    StartListUpdates::PACKET_ID,
                    StopListUpdates::PACKET_ID,
                ][..],
            ),
            /* Illegal if GPS is not declared */
            (identity.has_gps, &[LocationInformation::PACKET_ID][..]),
            /* Illegal if live transport is not USB */
            (
                identity.is_usb_transport,
                &[
                    StartPowerUpdates::PACKET_ID,
                    StopPowerUpdates::PACKET_ID,
                    PowerSourceUpdate::PACKET_ID,
                ][..],
            ),
            /* Illegal if Wi-Fi capability is not declared */
            (
                identity.wifi_ssid.is_some(),
                &[AccessoryWiFiConfigurationInformation::PACKET_ID][..],
            ),
        ];

        let wants_rx = [
            (
                true,
                &[
                    NowPlayingUpdate::PACKET_ID,
                    DeviceInformationUpdate::PACKET_ID,
                    DeviceUUIDUpdate::PACKET_ID,
                    CallStateUpdate::PACKET_ID,
                    ListUpdate::PACKET_ID,
                ][..],
            ),
            /* Illegal if GPS is not declared */
            (
                identity.has_gps,
                &[StartLocationInformation::PACKET_ID, StopLocationInformation::PACKET_ID][..],
            ),
            /* Illegal if EA session is not declared */
            (
                false,
                &[
                    StartExternalAccessoryProtocolSession::PACKET_ID,
                    StopExternalAccessoryProtocolSession::PACKET_ID,
                ][..],
            ),
            /* Illegal if Wi-Fi capability is not declared */
            (
                identity.wifi_ssid.is_some(),
                &[RequestAccessoryWiFiConfigurationInformation::PACKET_ID][..],
            ),
        ];

        id.messages_sent_by_accessory = IdentificationInformation::pack_ids(&flatten_wants(&wants_tx));
        id.messages_received_from_device = IdentificationInformation::pack_ids(&flatten_wants(&wants_rx));
        id.power_providing_capability = Some(PowerProvidingCapability::Advanced);
        id.maximum_current_drawn_from_device = Some(0u16);
        id.supported_language = vec!["en".into()];
        id.current_language = Some("en".into());
        id.vehicle_information_component = Some(VehicleInformationComponent {
            identifier: 1,
            name: "VEH_INFO_USE".into(),
            display_name: identity.display_name.clone(),
            engine_type: vec![EngineTypes::Gasoline],
            ..VehicleInformationComponent::default()
        });

        if identity.has_gps {
            id.location_information_component = Some(LocationInformationComponent {
                identifier: 4001,
                name: "LOC_USE".into(),
                global_positioning_system_fix_data: CsmFlag::Yes,
                recommended_minimum_specific_gps_transit_data: CsmFlag::Yes,
                gps_satellites_in_view: CsmFlag::No,
                vehicle_speed_data: CsmFlag::Yes,
                vehicle_gyro_data: CsmFlag::No,
                vehicle_accelerometer_data: CsmFlag::No,
                vehicle_heading_data: CsmFlag::No,
            });
        }

        if let Some(ncm_iface) = identity.ncm_iface {
            id.usb_host_transport_component = Some(USBHostTransportComponent {
                transport_component_identifier: 1001,
                transport_component_name: "USB_USE".into(),
                transport_supports_iap2_connection: CsmFlag::Yes,
                usb_host_transport_car_play_interface_number: Some(ncm_iface),
                transport_supports_car_play: CsmFlag::Yes,
                ..USBHostTransportComponent::default()
            });
        }

        if let Some(bt_mac) = identity.bt_mac {
            let mac_bytes = bt_mac.into_array();

            id.bluetooth_transport_component = vec![BluetoothTransportComponent {
                transport_component_identifier: 1,
                transport_component_name: "IAP2-Bluetooth".into(),
                transport_supports_iap2_connection: CsmFlag::Yes,
                bluetooth_transport_media_access_control_address: mac_bytes,
            }];
        }

        if identity.wifi_ssid.is_some() {
            id.wireless_car_play_transport_component = vec![WirelessCarPlayTransportComponent {
                transport_component_identifier: 2,
                transport_component_name: "IAP2-Wireless".into(),
                transport_supports_iap2_connection: CsmFlag::Yes,
                transport_supports_car_play: CsmFlag::Yes,
                ..WirelessCarPlayTransportComponent::default()
            }];
        }

        id
    }

    pub fn wifi(identity: &CarPlaySessionIdentity) -> Option<AccessoryWiFiConfigurationInformation> {
        let wifi_ssid = identity.wifi_ssid.clone()?;

        Some(AccessoryWiFiConfigurationInformation {
            wifi_ssid: wifi_ssid.clone(),
            passphrase: identity.wifi_passphrase.clone(),
            security_type: match (identity.wifi_is_wpa, identity.wifi_passphrase.clone()) {
                (true, Some(_)) => Some(AccessoryWiFiConfigurationSecurityType::Wpa2PersonalWpa3PersonalTransitionMode),
                (false, Some(_)) => Some(AccessoryWiFiConfigurationSecurityType::Wep),
                _ => Some(AccessoryWiFiConfigurationSecurityType::None),
            },
            channel: identity.wifi_channel,
        })
    }
}

#[async_trait]
impl CsmSession for CarPlayServerSession {
    async fn start(&mut self, _handle: CsmClientHandleRef) -> CsmSessionResult<()> {
        Ok(())
    }

    async fn on_file_event(&mut self, id: u8, ev: CsmFileTransferEvent, _handle: CsmClientHandleRef) -> CsmSessionResult<()> {
        if Some(id) != self.now_playing_next_cover_art {
            debug!("Ignored event for file transfer id {id}");
            return Ok(());
        }

        match ev {
            CsmFileTransferEvent::Completed { data, size, .. } => {
                let transfer_start = self.cover_art_transfer_start.unwrap_or(Instant::now());
                info!("New cover art with size {size}; took {:?}", Instant::now() - transfer_start);
                self.publish(CarPlayServerSessionEventTx::CoverArt(data));
            }
            CsmFileTransferEvent::Cancelled => {
                warn!("Cover art transfer was cancelled at file id {id}");
                self.publish(CarPlayServerSessionEventTx::CoverArtFailure);
            }
            _ => {}
        }
        Ok(())
    }

    async fn respond(&mut self, packet: CsmPacketBox, _handle: CsmClientHandleRef) -> CsmSessionResult<()> {
        debug!("Received from iPhone @ {:?}: {:?}", Instant::now() - self.start, packet);

        // if let Some(_) = packet.cast::<IdentificationAccepted>() {
        //     _handle.send(&PowerSourceUpdate {
        //         available_current_for_device: Some(1000),
        //         device_battery_should_charge_if_power_is_present: Some(true),
        //     })?;
        // }

        if let Some(np) = packet.cast::<NowPlayingUpdate>() {
            self.on_now_playing(np.clone());
        }

        if self.identity.has_gps && let Some(start_location) = packet.cast::<StartLocationInformation>() {
            self.gps_wants_gpgga = Self::gps_request_accepts_sentence(start_location, true);
            self.gps_wants_gprmc = Self::gps_request_accepts_sentence(start_location, false);
            self.gps_sub = self.gps_wants_gpgga || self.gps_wants_gprmc;
            // Publish only when an advertised sentence type is actually requested.
            if self.gps_sub {
                self.publish(CarPlayServerSessionEventTx::StartLocationInformation(start_location.clone()));
            } else {
                warn!("Ignoring StartLocationInformation with no supported GNSS sentence requested");
            }
        }

        if self.identity.has_gps && let Some(stop_location) = packet.cast::<StopLocationInformation>() {
            self.gps_sub = false;
            self.gps_wants_gpgga = false;
            self.gps_wants_gprmc = false;
            self.publish(CarPlayServerSessionEventTx::StopLocationInformat(stop_location.clone()));
        }

        if packet.cast::<AuthenticationSucceeded>().is_some() {
            handshake_trace("authentication_succeeded");
            // _handle.send(&StartPowerUpdates {
            //     maximum_current_drawn_from_accessory: CsmFlag::Yes,
            //     device_battery_will_charge_if_power_is_present: CsmFlag::Yes,
            //     ..StartPowerUpdates::default()
            // })?;
            // _handle.send(&PowerSourceUpdate {
            //     available_current_for_device: Some(1000),
            //     device_battery_should_charge_if_power_is_present: Some(true),
            // })?;

            if self.identity.wants_now_playing {
                _handle.send(&StartNowPlayingUpdates::all())?;
            }
        }

        if ClientSessionHelper::handle_auth(self.mfi.clone(), &packet, _handle.clone()).await? {
            debug!("Handled auth");
            return Ok(());
        }

        let mut accepted = false;
        let mut responded_to_wifi = false;

        if ClientSessionHelper::handle_id(&packet, _handle.clone(), &mut accepted, &mut self.id, &mut self.identification_retried).await? {
            debug!("Handled id");
            if accepted { handshake_trace("identification_accepted"); }
            return Ok(());
        }

        if let Some(wifi) = self.wifi.as_ref()
            && ClientSessionHelper::handle_wifi(&packet, _handle.clone(), &mut responded_to_wifi, wifi).await?
        {
            if responded_to_wifi { handshake_trace("wifi_configuration_sent"); }
            debug!("Handled wifi");
            return Ok(());
        }

        return Ok(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::location;
    use catplay_csm::decoder::AsCsmPacket;
    use catplay_iap2_client::{CsmClientHandle, CsmRemote, CsmSessionStatus};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct FakeHandle {
        sent: Mutex<Vec<String>>,
    }

    impl FakeHandle {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }
        fn sent_count(&self) -> usize {
            self.sent.lock().unwrap().len()
        }
        fn sent(&self) -> Vec<String> {
            self.sent.lock().unwrap().clone()
        }
    }

    impl CsmClientHandle for FakeHandle {
        fn disconnect(&self) {}
        fn is_server(&self) -> bool { true }
        fn is_closed(&self) -> bool { false }
        fn is_downgrade(&self) -> bool { false }
        fn is_writable(&self) -> bool { true }
        fn remote(&self) -> &CsmRemote { unimplemented!("not used by location tests") }
        fn status(&self) -> CsmSessionStatus { unimplemented!("not used by location tests") }
        fn send(&self, packet: &dyn AsCsmPacket) -> CsmSessionResult<()> {
            let label = match packet.as_csm().cast::<LocationInformation>() {
                Some(loc) => loc.nmea_sentence.join("|"),
                None => "packet".into(),
            };
            self.sent.lock().unwrap().push(label);
            Ok(())
        }
        fn send_all(&self, packets: &[CsmPacketBox]) -> CsmSessionResult<()> {
            self.sent.lock().unwrap().extend(packets.iter().map(|_| "packet".into()));
            Ok(())
        }
        fn send_file_reserve(&self) -> Option<u8> { None }
        fn send_file(&self, _file_id: u8, _file_type: u16, _setup_data: &[u8], _source: Vec<u8>) {}
    }

    fn test_session(has_gps: bool) -> (CarPlayServerSession, mpsc::UnboundedSender<CarPlayServerSessionEventRx>, mpsc::UnboundedReceiver<CarPlayServerSessionEventTx>) {
        CarPlayServerSession::new(None, CarPlaySessionIdentity { has_gps, ..Default::default() })
    }

    #[test]
    fn default_usb_and_wireless_identity_do_not_advertise_gnss() {
        for is_usb_transport in [false, true] {
            let identity = CarPlaySessionIdentity {
                is_usb_transport,
                ..Default::default()
            };
            let id = CarPlayServerSession::id(&identity);
            assert!(id.location_information_component.is_none());
            let with_source = CarPlayServerSession::id(&CarPlaySessionIdentity {
                has_gps: true,
                ..identity
            });
            assert!(with_source.location_information_component.is_some());
            assert_ne!(id.messages_sent_by_accessory, with_source.messages_sent_by_accessory);
            assert_ne!(id.messages_received_from_device, with_source.messages_received_from_device);
        }
    }

    #[test]
    fn session_starts_without_gps_subscription() {
        let (session, _feed_tx, _ev_rx) = test_session(true);
        assert!(!session.gps_sub);
        let (session2, _feed_tx2, _ev_rx2) = test_session(false);
        assert!(!session2.gps_sub);
    }

    #[test]
    fn feed_gps_drops_when_not_subscribed_and_sends_when_subscribed() {
        let (mut session, _feed_tx, _ev_rx) = test_session(true);
        let handle = FakeHandle::new();
        let handle_ref: CsmClientHandleRef = handle.clone();

        let gprmc = crate::location::SyntheticGnssFix::synthetic_test_fixture().to_gprmc_sentence().unwrap();
        let packet = GPRMCDataStatusValuesNotification {
            gprmc_data_status_value_a: CsmFlag::Yes,
            gprmc_data_status_value_v: CsmFlag::Yes,
            gprmc_data_status_value_x: CsmFlag::No,
        };

        // Not subscribed: must not send.
        session.on_event(CarPlayServerSessionEventRx::FeedGpsGprmc(packet.clone()), handle_ref.clone());
        assert_eq!(handle.sent_count(), 0);

        // Subscribed but sentence type not requested: must not send.
        session.gps_sub = true;
        session.gps_wants_gpgga = false;
        session.gps_wants_gprmc = false;
        session.on_event(CarPlayServerSessionEventRx::FeedGpsGprmc(packet.clone()), handle_ref.clone());
        assert_eq!(handle.sent_count(), 0);

        // Subscribed and requested: forwards.
        session.gps_wants_gprmc = true;
        session.on_event(CarPlayServerSessionEventRx::FeedGpsGprmc(packet), handle_ref.clone());
        assert_eq!(handle.sent_count(), 1);

        // NMEA feed also forwards only while subscribed/requested.
        let nmea = LocationInformation { nmea_sentence: vec![gprmc.clone().into()] };
        session.on_event(CarPlayServerSessionEventRx::FeedGpsNmea(nmea), handle_ref.clone());
        assert_eq!(handle.sent_count(), 2);

        // Stop subscription: drop again.
        session.gps_sub = false;
        let nmea2 = LocationInformation { nmea_sentence: vec![gprmc.into()] };
        session.on_event(CarPlayServerSessionEventRx::FeedGpsNmea(nmea2), handle_ref);
        assert_eq!(handle.sent_count(), 2);
    }

    fn start_location_request(gpgga: CsmFlag, gprmc: CsmFlag, satellites: CsmFlag, speed: CsmFlag) -> StartLocationInformation {
        StartLocationInformation {
            global_positioning_system_fix_data: gpgga,
            recommended_minimum_specific_gps_transit_data: gprmc,
            gps_satellites_in_view: satellites,
            vehicle_speed_data: speed,
            vehicle_gyro_data: CsmFlag::No,
            vehicle_accelerometer_data: CsmFlag::No,
            vehicle_heading_data: CsmFlag::No,
            nmea_sentence_rsvd_interval_min: None,
            nmea_sentence_gpgga_interval_min: None,
            nmea_sentence_gprmc_interval_min: None,
            nmea_sentence_gpgsv_interval_min: None,
            nmea_sentence_pascd_interval_min: None,
            nmea_sentence_pagcd_interval_min: None,
            nmea_sentence_paacd_interval_min: None,
            nmea_sentence_gphdt_interval_min: None,
        }
    }

    /// Drives the real `respond` path rather than mutating private state, so a
    /// regression in Start/Stop wiring is observable here.
    async fn respond_packet(session: &mut CarPlayServerSession, packet: CsmPacketBox, handle: CsmClientHandleRef) {
        session
            .respond(packet, handle)
            .await
            .expect("respond should accept a location packet");
    }

    fn fixture_sentences() -> (String, String) {
        let fix = location::SyntheticGnssFix::synthetic_test_fixture();
        (fix.to_gpgga_sentence().unwrap(), fix.to_gprmc_sentence().unwrap())
    }

    #[tokio::test]
    async fn start_location_packet_subscribes_and_forwards_requested_sentence() {
        let (mut session, _feed_tx, mut ev_rx) = test_session(true);
        let handle = FakeHandle::new();
        let handle_ref: CsmClientHandleRef = handle.clone();
        let (gpgga, gprmc) = fixture_sentences();

        // Request only GPGGA through the real StartLocationInformation packet path.
        let start = start_location_request(CsmFlag::Yes, CsmFlag::No, CsmFlag::No, CsmFlag::No);
        respond_packet(&mut session, start.into(), handle_ref.clone()).await;

        assert!(session.gps_sub, "requested supported sentence must subscribe");
        assert!(session.gps_wants_gpgga);
        assert!(!session.gps_wants_gprmc);
        assert!(
            matches!(
                ev_rx.try_next(),
                Ok(Some(CarPlayServerSessionEventTx::StartLocationInformation(_)))
            ),
            "a usable request must publish StartLocationInformation downstream"
        );

        session.on_event(
            CarPlayServerSessionEventRx::FeedGpsNmea(LocationInformation { nmea_sentence: vec![gprmc.clone()] }),
            handle_ref.clone(),
        );
        assert_eq!(handle.sent_count(), 0, "unrequested GPRMC must not be forwarded");
        session.on_event(
            CarPlayServerSessionEventRx::FeedGpsNmea(LocationInformation { nmea_sentence: vec![gpgga.clone()] }),
            handle_ref,
        );
        assert_eq!(handle.sent(), vec![gpgga], "requested GPGGA must be forwarded");
    }

    #[tokio::test]
    async fn stop_location_packet_clears_subscription_and_stops_forwarding() {
        let (mut session, _feed_tx, mut ev_rx) = test_session(true);
        let handle = FakeHandle::new();
        let handle_ref: CsmClientHandleRef = handle.clone();
        let (gpgga, _gprmc) = fixture_sentences();

        let start = start_location_request(CsmFlag::Yes, CsmFlag::No, CsmFlag::No, CsmFlag::No);
        respond_packet(&mut session, start.into(), handle_ref.clone()).await;
        while matches!(ev_rx.try_next(), Ok(Some(_))) {}

        respond_packet(&mut session, StopLocationInformation {}.into(), handle_ref.clone()).await;
        assert!(!session.gps_sub);
        assert!(!session.gps_wants_gpgga);
        assert!(!session.gps_wants_gprmc);
        assert!(
            matches!(
                ev_rx.try_next(),
                Ok(Some(CarPlayServerSessionEventTx::StopLocationInformat(_)))
            ),
            "StopLocationInformation must publish downstream"
        );

        session.on_event(
            CarPlayServerSessionEventRx::FeedGpsNmea(LocationInformation { nmea_sentence: vec![gpgga] }),
            handle_ref,
        );
        assert_eq!(handle.sent_count(), 0, "stopped session must not forward");
    }

    #[tokio::test]
    async fn start_location_packet_with_only_unsupported_sentences_does_not_subscribe() {
        let (mut session, _feed_tx, mut ev_rx) = test_session(true);
        let handle = FakeHandle::new();
        let handle_ref: CsmClientHandleRef = handle.clone();
        let (gpgga, _gprmc) = fixture_sentences();

        // Only unsupported/unmapped categories requested (satellites/speed), no GPGGA/GPRMC.
        let start = start_location_request(CsmFlag::No, CsmFlag::No, CsmFlag::Yes, CsmFlag::Yes);
        respond_packet(&mut session, start.into(), handle_ref.clone()).await;

        assert!(!session.gps_sub);
        assert!(!session.gps_wants_gpgga);
        assert!(!session.gps_wants_gprmc);
        assert!(
            ev_rx.try_next().is_err(),
            "an unusable request must not publish StartLocationInformation downstream"
        );

        session.on_event(
            CarPlayServerSessionEventRx::FeedGpsNmea(LocationInformation { nmea_sentence: vec![gpgga] }),
            handle_ref,
        );
        assert_eq!(handle.sent_count(), 0);
    }

    #[tokio::test]
    async fn start_location_packet_ignored_without_gps_capability() {
        let (mut session, _feed_tx, mut ev_rx) = test_session(false);
        let handle = FakeHandle::new();
        let handle_ref: CsmClientHandleRef = handle.clone();

        let start = start_location_request(CsmFlag::Yes, CsmFlag::Yes, CsmFlag::No, CsmFlag::No);
        respond_packet(&mut session, start.into(), handle_ref).await;

        assert!(!session.gps_sub, "no has_gps capability means no subscription");
        assert!(!session.gps_wants_gpgga);
        assert!(!session.gps_wants_gprmc);
        assert!(ev_rx.try_next().is_err());
    }

    #[tokio::test]
    async fn mixed_nmea_batch_forwards_only_requested_sentences_in_any_order() {
        let (mut session, _feed_tx, _ev_rx) = test_session(true);
        let handle = FakeHandle::new();
        let handle_ref: CsmClientHandleRef = handle.clone();
        let (gpgga, gprmc) = fixture_sentences();

        // Subscribe to GPRMC only; mixed packets must still deliver GPRMC exactly once.
        let start = start_location_request(CsmFlag::No, CsmFlag::Yes, CsmFlag::No, CsmFlag::No);
        respond_packet(&mut session, start.into(), handle_ref.clone()).await;
        assert!(session.gps_sub);
        assert!(session.gps_wants_gprmc);
        assert!(!session.gps_wants_gpgga);

        // Requested sentence last in the batch.
        session.on_event(
            CarPlayServerSessionEventRx::FeedGpsNmea(LocationInformation {
                nmea_sentence: vec![gpgga.clone(), gprmc.clone()],
            }),
            handle_ref.clone(),
        );
        assert_eq!(
            handle.sent(),
            vec![gprmc.clone()],
            "only the requested GPRMC is delivered when it trails an unrequested GPGGA"
        );

        // Requested sentence first in the batch.
        session.on_event(
            CarPlayServerSessionEventRx::FeedGpsNmea(LocationInformation {
                nmea_sentence: vec![gprmc.clone(), gpgga.clone()],
            }),
            handle_ref.clone(),
        );
        assert_eq!(
            handle.sent(),
            vec![gprmc.clone(), gprmc.clone()],
            "requested GPRMC is delivered exactly once when it leads an unrequested GPGGA"
        );

        // A batch with no requested sentences at all is dropped entirely.
        session.on_event(
            CarPlayServerSessionEventRx::FeedGpsNmea(LocationInformation { nmea_sentence: vec![gpgga] }),
            handle_ref,
        );
        assert_eq!(handle.sent_count(), 2, "no requested sentence means nothing is forwarded");
    }

    #[tokio::test]
    async fn malformed_nmea_is_dropped_but_valid_requested_sentence_in_batch_is_forwarded() {
        let (mut session, _feed_tx, _ev_rx) = test_session(true);
        let handle = FakeHandle::new();
        let handle_ref: CsmClientHandleRef = handle.clone();
        let (_gpgga, gprmc) = fixture_sentences();

        let start = start_location_request(CsmFlag::No, CsmFlag::Yes, CsmFlag::No, CsmFlag::No);
        respond_packet(&mut session, start.into(), handle_ref.clone()).await;

        // Sole malformed sentence: nothing forwarded.
        session.on_event(
            CarPlayServerSessionEventRx::FeedGpsNmea(LocationInformation { nmea_sentence: vec!["$GPRMC,broken*00".into()] }),
            handle_ref.clone(),
        );
        assert_eq!(handle.sent_count(), 0);

        // Malformed sentence alongside a valid requested one: only the valid one is forwarded.
        session.on_event(
            CarPlayServerSessionEventRx::FeedGpsNmea(LocationInformation {
                nmea_sentence: vec!["$GPRMC,broken*00".into(), gprmc.clone()],
            }),
            handle_ref,
        );
        assert_eq!(handle.sent(), vec![gprmc]);
    }

    #[test]
    fn advertised_location_component_matches_supported_sentences_only() {
        let id = CarPlayServerSession::id(&CarPlaySessionIdentity { has_gps: true, ..Default::default() });
        let loc = id.location_information_component.expect("has_gps advertises component");
        assert_eq!(loc.global_positioning_system_fix_data, CsmFlag::Yes);
        assert_eq!(loc.recommended_minimum_specific_gps_transit_data, CsmFlag::Yes);
        assert_eq!(loc.vehicle_speed_data, CsmFlag::Yes);
        assert_eq!(loc.gps_satellites_in_view, CsmFlag::No);
        assert_eq!(loc.vehicle_gyro_data, CsmFlag::No);
        assert_eq!(loc.vehicle_accelerometer_data, CsmFlag::No);
        assert_eq!(loc.vehicle_heading_data, CsmFlag::No);
    }

    #[test]
    fn synthetic_nmea_fixture_is_not_real_location_and_is_valid() {
        let fix = crate::location::SyntheticGnssFix::synthetic_test_fixture();
        let gprmc = fix.to_gprmc_sentence().unwrap();
        assert!(gprmc.starts_with("$GPRMC,"));
        assert!(crate::location::validate_nmea_sentence(&gprmc).is_ok());
        // Must not contain a real-looking non-zero coordinate in this synthetic fixture.
        assert!(gprmc.contains(",0000.0000,N,00000.0000,E,"));
    }
}

// Host-mode carkit uses the existing MFi and identification responder,
// but explicitly tracks the three independent prerequisites for a wired start.
#[cfg(all(feature = "usb-host-system-mux", target_os = "linux"))]
mod host_wired {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
    pub struct HostWiredStatus {
        pub identified: bool,
        pub authenticated: bool,
        pub available: bool,
    }

    impl HostWiredStatus {
        pub fn ready(self) -> bool {
            self.identified && self.authenticated && self.available
        }

        fn observe(&mut self, packet: &CsmPacketBox) {
            if packet.cast::<AuthenticationFailed>().is_some() || packet.cast::<IdentificationRejected>().is_some() {
                *self = Self::default();
            } else if packet.cast::<AuthenticationSucceeded>().is_some() {
                self.authenticated = true;
            } else if packet.cast::<IdentificationAccepted>().is_some() {
                self.identified = true;
            } else if let Some(avail) = packet.cast::<CarPlayAvailability>() {
                self.available = avail.wired_attributes.as_ref().is_some_and(|w| w.available);
            }
        }
    }

    #[derive(Clone, Default)]
    pub(crate) struct HostWiredHandshake(Arc<Mutex<HostWiredStatus>>);
    impl HostWiredHandshake {
        pub(crate) fn status(&self) -> HostWiredStatus {
            *self.0.lock().unwrap()
        }
    }

    pub(crate) struct HostWiredSession {
        inner: CarPlayServerSession,
        handshake: HostWiredHandshake,
    }

    fn host_identification(identity: &CarPlaySessionIdentity) -> IdentificationInformation {
        let mut id = CarPlayServerSession::id(identity);
        let mut tx = IdentificationInformation::unpack_ids(&id.messages_sent_by_accessory);
        if !tx.contains(&CarPlayStartSession::PACKET_ID) {
            tx.push(CarPlayStartSession::PACKET_ID);
        }
        id.messages_sent_by_accessory = IdentificationInformation::pack_ids(&tx);
        let mut rx = IdentificationInformation::unpack_ids(&id.messages_received_from_device);
        if !rx.contains(&CarPlayAvailability::PACKET_ID) {
            rx.push(CarPlayAvailability::PACKET_ID);
        }
        id.messages_received_from_device = IdentificationInformation::pack_ids(&rx);
        id
    }

    impl HostWiredSession {
        pub(crate) fn new(mfi: MfiDeficeRef, mut identity: CarPlaySessionIdentity, advertised_interface: u8) -> (Self, HostWiredHandshake) {
            identity.is_usb_transport = true;
            identity.ncm_iface = Some(advertised_interface);
            identity.bt_mac = None;
            identity.wifi_ssid = None;
            identity.wifi_passphrase = None;
            let (mut inner, _, _) = CarPlayServerSession::new(Some(mfi), identity);
            inner.id = host_identification(&inner.identity);
            let handshake = HostWiredHandshake::default();
            (
                Self {
                    inner,
                    handshake: handshake.clone(),
                },
                handshake,
            )
        }
    }

    impl Drop for HostWiredSession {
        fn drop(&mut self) {
            *self.handshake.0.lock().unwrap() = HostWiredStatus::default();
        }
    }

    #[async_trait]
    impl CsmSession for HostWiredSession {
        async fn start(&mut self, handle: CsmClientHandleRef) -> CsmSessionResult<()> {
            // Host-mode reports require identification promptly after link
            // negotiation; the existing responder also handles a later request.
            self.inner.start(handle.clone()).await?;
            handle.send(&self.inner.id)
        }

        async fn respond(&mut self, packet: CsmPacketBox, handle: CsmClientHandleRef) -> CsmSessionResult<()> {
            let mut next = self.handshake.status();
            next.observe(&packet);
            let result = self.inner.respond(packet, handle).await;
            let mut state = self.handshake.0.lock().unwrap();
            if result.is_ok() {
                *state = next;
            } else {
                *state = HostWiredStatus::default();
            }
            result
        }

        async fn on_file_event(&mut self, id: u8, event: CsmFileTransferEvent, handle: CsmClientHandleRef) -> CsmSessionResult<()> {
            self.inner.on_file_event(id, event, handle).await
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn readiness_requires_all_three_and_revokes_on_unavailability() {
            let mut state = HostWiredStatus::default();
            let available = CarPlayAvailability {
                wired_attributes: Some(CarPlayAvailabilityWiredAttributes {
                    available: true,
                    ..Default::default()
                }),
                ..Default::default()
            };
            state.observe(&available.into());
            assert!(!state.ready());
            state.observe(&IdentificationAccepted::default().into());
            assert!(!state.ready());
            state.observe(&AuthenticationSucceeded::default().into());
            assert!(state.ready());
            state.observe(&CarPlayAvailability::default().into());
            assert!(!state.ready());
            state.observe(
                &CarPlayAvailability {
                    wired_attributes: Some(CarPlayAvailabilityWiredAttributes {
                        available: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                }
                .into(),
            );
            assert!(state.ready());
            state.observe(&AuthenticationFailed::default().into());
            assert_eq!(state, HostWiredStatus::default());
        }

        #[test]
        fn host_declares_start_availability_and_explicit_interface_only() {
            let identity = CarPlaySessionIdentity {
                is_usb_transport: true,
                ncm_iface: Some(7),
                ..Default::default()
            };
            let ordinary = CarPlayServerSession::id(&identity);
            let id = host_identification(&identity);
            assert!(!IdentificationInformation::unpack_ids(&ordinary.messages_sent_by_accessory).contains(&CarPlayStartSession::PACKET_ID));
            assert!(IdentificationInformation::unpack_ids(&id.messages_sent_by_accessory).contains(&CarPlayStartSession::PACKET_ID));
            assert!(IdentificationInformation::unpack_ids(&id.messages_received_from_device).contains(&CarPlayAvailability::PACKET_ID));
            assert_eq!(
                id.usb_host_transport_component
                    .unwrap()
                    .usb_host_transport_car_play_interface_number,
                Some(7)
            );
        }
    }
}

#[cfg(all(feature = "usb-host-system-mux", target_os = "linux"))]
pub use host_wired::HostWiredStatus;
#[cfg(all(feature = "usb-host-system-mux", target_os = "linux"))]
pub(crate) use host_wired::{HostWiredHandshake, HostWiredSession};
