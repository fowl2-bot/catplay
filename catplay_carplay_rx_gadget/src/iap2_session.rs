use std::time::Instant;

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
    decoder::{CsmFlag, CsmPacketBox, CsmPacketId, CsmUnknownPacket},
    msg::*,
};

/// Only a well-formed five-letter NMEA talker/sentence type may enter the
/// observation key. Malformed sentences with a valid checksum could otherwise
/// carry coordinates or other payload text in their first field.
fn nmea_sentence_type_key(sentence_type: &str) -> &str {
    if sentence_type.len() == 5 && sentence_type.bytes().all(|byte| byte.is_ascii_uppercase()) {
        sentence_type
    } else {
        "invalid_type"
    }
}

/// A CSM session to connect with iPhone's iAP2 over USB, Bluetooth(Wi-Fi details advertisement only), or AirPlay RTSP transports.
pub struct CarPlayServerSession {
    mfi: Option<MfiDeficeRef>,
    identity: CarPlaySessionIdentity,
    start: Instant,

    id: IdentificationInformation,
    identification_retried: bool,
    wifi: Option<AccessoryWiFiConfigurationInformation>,

    now_playing: Option<NowPlayingUpdate>,
    now_playing_next_cover_art: Option<u8>,
    cover_art_transfer_start: Option<Instant>,
    cover_art_offer_epoch: u64,
    cover_art_transfer_epoch: Option<u64>,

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

    /// Declare that `DeviceTimeUpdate` is accepted and publish it as a session event.
    pub wants_device_time: bool,

    /// Whether to subscribe to `CallStateUpdate`. Set only when the session events are consumed.
    pub wants_call_state: bool,

    /// Whether to subscribe to Power, Communications, NMEA Location and Route Guidance updates.
    /// Telemetry is private: packet debug logs are suppressed whenever these updates are present.
    pub wants_telemetry: bool,

    /// This iAP2 session is tunnelled over wireless CarPlay (AirPlay RTSP). Declares the wireless CarPlay
    /// transport without Wi-Fi credentials and subscribes to text-only Now Playing (no file transfers).
    pub over_wireless_carplay: bool,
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
            wants_device_time: false,
            wants_call_state: false,
            wants_telemetry: false,
            over_wireless_carplay: false,
        }
    }
}

#[allow(clippy::large_enum_variant)]
pub enum CarPlayServerSessionEventTx {
    /// Call status change. Contains personal data: never print it.
    CallStateUpdate(CallStateUpdate),
    /// iPhone requests regular GPS updates.
    StartLocationInformation(StartLocationInformation),
    /// iPhone no longer needs regular GPS updates.
    StopLocationInformat(StopLocationInformation),

    /// The NowPlaying update exactly as the iPhone sent it. Published before [`Self::NowPlayingMerged`].
    /// Use this where a stale merged value (such as the previous track's position) must not be repeated.
    NowPlayingDelta(NowPlayingUpdate),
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

    /// The phone's clock and time zone. Published only with [`CarPlaySessionIdentity::wants_device_time`].
    DeviceTimeUpdate(DeviceTimeUpdate),

    /// Phone power status. Published only with [`CarPlaySessionIdentity::wants_telemetry`].
    PowerUpdate(PowerUpdate),
    /// Phone communications status. Contains carrier text: never print it.
    CommunicationsUpdate(CommunicationsUpdate),
    /// Car-to-phone NMEA sentences received through [`CarPlayServerSessionEventRx::FeedGpsNmea`].
    /// Contains precise coordinates: never print them. No production car-side NMEA producer is
    /// connected to the wireless tunnel yet.
    LocationInformation(LocationInformation),
    /// Route guidance state. Contains destination and road text: never print it.
    RouteGuidanceUpdate(RouteGuidanceUpdate),
    /// Route guidance maneuver information. Contains road and maneuver text: never print it.
    RouteGuidanceManeuverInformation(RouteGuidanceManeuverInformation),
}

pub enum CarPlayServerSessionEventRx {
    /// Feed GPS GPRMC data.
    FeedGpsGprmc(GPRMCDataStatusValuesNotification),
    /// Feed GPS NMEA data.
    FeedGpsNmea(LocationInformation),
}

impl CarPlayServerSession {
    fn publish(&mut self, event: CarPlayServerSessionEventTx) {
        let _ = self.events_tx.unbounded_send(event);
    }

    /// Packets carrying private telemetry, personal metadata, device identifiers or
    /// credentials are never packet-debug logged, regardless of transport.
    fn is_private_packet(packet: &CsmPacketBox) -> bool {
        packet.cast::<NowPlayingUpdate>().is_some()
            || packet.cast::<CallStateUpdate>().is_some()
            || packet.cast::<PowerUpdate>().is_some()
            || packet.cast::<CommunicationsUpdate>().is_some()
            || packet.cast::<LocationInformation>().is_some()
            || packet.cast::<RouteGuidanceUpdate>().is_some()
            || packet.cast::<RouteGuidanceManeuverInformation>().is_some()
            || packet.cast::<AccessoryWiFiConfigurationInformation>().is_some()
            || packet.cast::<WiFiInformation>().is_some()
            || packet.cast::<CarPlayStartSession>().is_some()
            || packet.cast::<AuthenticationCertificate>().is_some()
            || packet.cast::<AuthenticationResponse>().is_some()
            || packet.cast::<AccessoryAuthenticationSerialNumber>().is_some()
            || packet.cast::<RequestAuthenticationChallengeResponse>().is_some()
            || packet.cast::<InitiateCall>().is_some()
            || packet.cast::<AcceptCall>().is_some()
            || packet.cast::<EndCall>().is_some()
            || packet.cast::<OOBBTPairingLinkKeyInformation>().is_some()
            || packet.cast::<BluetoothPairingAccessoryInformation>().is_some()
            || packet.cast::<AccessoryBluetoothLowEnergyPairingInformation>().is_some()
            || packet.cast::<DeviceBluetoothLowEnergyPairingInformation>().is_some()
            || packet.cast::<DeviceBluetoothLowEnergyPairingData>().is_some()
            || packet.cast::<AccessoryBluetoothLowEnergyPairingData>().is_some()
            || packet.cast::<ListUpdate>().is_some()
            || packet.cast::<DestinationInformation>().is_some()
            || packet.cast::<MediaLibraryInformation>().is_some()
            || packet.cast::<MediaLibraryUpdate>().is_some()
            || packet.cast::<DeviceInformationUpdate>().is_some()
            || packet.cast::<DeviceUUIDUpdate>().is_some()
            || packet.cast::<DeviceTransportIdentifierNotification>().is_some()
            || packet.cast::<IdentificationInformation>().is_some()
            || packet.cast::<IdentificationInformationUpdate>().is_some()
            || packet.cast::<AvailableDigitalCarKeys>().is_some()
            || packet.cast::<MatchedDigitalCarKeys>().is_some()
            || packet.cast::<VehicleStatusUpdate>().is_some()
    }

    /// The tunnelled session exists for private metadata, so its packets are never printed.
    fn should_log_packet(&self, packet: &CsmPacketBox) -> bool {
        !self.identity.over_wireless_carplay && !Self::is_private_packet(packet)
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
                // Passive telemetry tap for car->phone NMEA; forwarding remains gated below.
                if self.identity.wants_telemetry {
                    self.publish(CarPlayServerSessionEventTx::LocationInformation(packet.clone()));
                }
                if !self.gps_sub {
                    warn!("Ignoring NMEA because GPS sub is inactive");
                    return;
                }
                // A LocationInformation message may aggregate several independent NMEA
                // sentence parameters. Filter each sentence on its own: keep requested
                // supported types in their original order and drop unrequested,
                // unsupported or invalid ones. Nothing establishes all-or-nothing
                // delivery for the whole message.
                let mut accepted = Vec::new();
                for sentence in &packet.nmea_sentence {
                    let sentence: &str = sentence.as_ref();
                    let wanted = match crate::location::validate_nmea_sentence(sentence) {
                        Ok("GPGGA") => self.gps_wants_gpgga,
                        Ok("GPRMC") => self.gps_wants_gprmc,
                        Ok(kind) => {
                            catplay_carplay::unknown_protocol::record_key(
                                "gps",
                                "nmea_sentence",
                                nmea_sentence_type_key(kind),
                            );
                            warn!("Ignoring unsupported NMEA GPS sentence type");
                            continue;
                        }
                        Err(_) => {
                            warn!("Ignoring invalid NMEA GPS sentence");
                            continue;
                        }
                    };
                    if wanted {
                        accepted.push(sentence.to_owned());
                    }
                }
                if accepted.is_empty() {
                    warn!("Ignoring NMEA because no requested supported sentence was present");
                    return;
                }
                let filtered = LocationInformation { nmea_sentence: accepted };
                if let Err(err) = _handle.send(&filtered) {
                    warn!("Failed to forward NMEA iAP2 GPS update: {err}");
                }
            }
        }
    }

    fn field_changed<T: PartialEq>(incoming: Option<&T>, current: Option<&T>) -> bool {
        matches!((incoming, current), (Some(incoming), Some(current)) if incoming != current)
    }

    /// `NowPlayingUpdate` is delta-merged; a repeated/absent field or an update
    /// that only enriches previously unknown metadata is not a new track.
    fn now_playing_track_changed(current: Option<&NowPlayingUpdate>, update: &NowPlayingUpdate) -> bool {
        let Some(incoming) = update.media_item_attributes.as_ref() else {
            return false;
        };
        let Some(current) = current.and_then(|state| state.media_item_attributes.as_ref()) else {
            return false;
        };
        Self::field_changed(
            incoming.media_item_persistent_identifier.as_ref(),
            current.media_item_persistent_identifier.as_ref(),
        ) || Self::field_changed(incoming.media_item_title.as_ref(), current.media_item_title.as_ref())
            || Self::field_changed(incoming.media_item_artist.as_ref(), current.media_item_artist.as_ref())
            || Self::field_changed(
                incoming.media_item_album_title.as_ref(),
                current.media_item_album_title.as_ref(),
            )
    }

    // Metadata is private: nothing here may log titles, artists or albums.
    pub fn on_now_playing(&mut self, np: NowPlayingUpdate) {
        self.publish(CarPlayServerSessionEventTx::NowPlayingDelta(np.clone()));

        let track_changed = Self::now_playing_track_changed(self.now_playing.as_ref(), &np);
        let incoming_artwork_id = np
            .media_item_attributes
            .as_ref()
            .and_then(|m| m.media_item_artwork_file_transfer_identifier);
        if incoming_artwork_id.is_some_and(|id| Some(id) != self.now_playing_next_cover_art) {
            let artwork_file_transfer_id = incoming_artwork_id.unwrap();
            info!("Cover art invalidated; waiting for transfer ID {artwork_file_transfer_id}");
            self.publish(CarPlayServerSessionEventTx::CoverArtInvalidated);
            self.cover_art_offer_epoch = self.cover_art_offer_epoch.saturating_add(1);
            // A different transfer id cannot complete under the old id.
            self.cover_art_transfer_epoch = None;
            self.now_playing_next_cover_art
                .replace(artwork_file_transfer_id);
            self.cover_art_transfer_start.replace(Instant::now());
        } else if track_changed && self.now_playing_next_cover_art.is_some() {
            // A new track invalidates previous artwork even when the phone
            // reuses the same artwork transfer identifier or omits it. Keep any
            // observed transfer epoch so an old completion with a reused id is stale.
            info!("Cover art invalidated by track change");
            self.publish(CarPlayServerSessionEventTx::CoverArtInvalidated);
            self.cover_art_offer_epoch = self.cover_art_offer_epoch.saturating_add(1);
            self.now_playing_next_cover_art = incoming_artwork_id;
            if incoming_artwork_id.is_none() {
                self.cover_art_transfer_epoch = None;
            }
            self.cover_art_transfer_start = incoming_artwork_id.map(|_| Instant::now());
        }

        if let Some(latest) = self.now_playing.as_mut() {
            latest.deep_merge(np);
        } else {
            self.now_playing = Some(np);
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
                now_playing_next_cover_art: None,
                cover_art_transfer_start: None,
                cover_art_offer_epoch: 0,
                cover_art_transfer_epoch: None,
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
            /* Opt-in passive telemetry subscribes without changing the USB power negotiation path. */
            (
                identity.wants_telemetry && !identity.is_usb_transport,
                &[
                    StartPowerUpdates::PACKET_ID,
                    StopPowerUpdates::PACKET_ID,
                    StartCommunicationsUpdates::PACKET_ID,
                    StopCommunicationsUpdates::PACKET_ID,
                    StartRouteGuidanceUpdates::PACKET_ID,
                    StopRouteGuidanceUpdates::PACKET_ID,
                ][..],
            ),
            (
                identity.wants_telemetry && identity.is_usb_transport,
                &[
                    StartCommunicationsUpdates::PACKET_ID,
                    StopCommunicationsUpdates::PACKET_ID,
                    StartRouteGuidanceUpdates::PACKET_ID,
                    StopRouteGuidanceUpdates::PACKET_ID,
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
            (identity.wants_device_time, &[DeviceTimeUpdate::PACKET_ID][..]),
            (
                identity.wants_telemetry,
                &[
                    PowerUpdate::PACKET_ID,
                    CommunicationsUpdate::PACKET_ID,
                    RouteGuidanceUpdate::PACKET_ID,
                    RouteGuidanceManeuverInformation::PACKET_ID,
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

        if identity.wants_telemetry {
            id.route_guidance_display_component = vec![RouteGuidanceDisplayComponent {
                identifier: 1,
                name: "ROUTE_GUIDANCE".into(),
                max_current_road_name_length: Some(64),
                max_destination_name_length: Some(64),
                max_after_maneuver_road_name_length: Some(64),
                max_maneuver_description_length: Some(64),
                max_guidance_maneuver_storage_capacity: Some(32),
                max_lane_guidance_description_length: Some(64),
                max_lane_guidance_storage_capacity: Some(8),
            }];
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

        if identity.wifi_ssid.is_some() || identity.over_wireless_carplay {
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

    /// Only what the passive call state keeps; no numbers, address book ids or labels.
    fn call_state_request() -> StartCallStateUpdates {
        StartCallStateUpdates {
            display_name: CsmFlag::Yes,
            status: CsmFlag::Yes,
            direction: CsmFlag::Yes,
            call_uuid: CsmFlag::Yes,
            is_conferenced: CsmFlag::Yes,
            disconnect_reason: CsmFlag::Yes,
            start_timestamp: CsmFlag::Yes,
            ..Default::default()
        }
    }

    /// Only the power fields kept by the passive status store.
    fn power_request() -> StartPowerUpdates {
        StartPowerUpdates {
            maximum_current_drawn_from_accessory: CsmFlag::Yes,
            device_battery_will_charge_if_power_is_present: CsmFlag::Yes,
            accessory_power_mode: CsmFlag::Yes,
            available_siphoning_current: CsmFlag::Yes,
            is_external_charger_connected: CsmFlag::Yes,
            battery_charging_state: CsmFlag::Yes,
            battery_charge_level: CsmFlag::Yes,
            charger_current: CsmFlag::Yes,
            charger_voltage: CsmFlag::Yes,
            reserve_current: CsmFlag::Yes,
            min_siphoning_current: CsmFlag::Yes,
            max_non_siphoning_current: CsmFlag::Yes,
        }
    }

    /// Only the communications fields kept by the passive status store.
    fn communications_request() -> StartCommunicationsUpdates {
        StartCommunicationsUpdates {
            signal_strength: CsmFlag::Yes,
            registration_status: CsmFlag::Yes,
            airplane_mode_status: CsmFlag::Yes,
            carrier_name: CsmFlag::Yes,
            mute_status: CsmFlag::Yes,
            current_call_count: CsmFlag::Yes,
            new_voicemail_count: CsmFlag::Yes,
            initiate_call_available: CsmFlag::Yes,
            end_and_accept_available: CsmFlag::Yes,
            hold_and_accept_available: CsmFlag::Yes,
            swap_available: CsmFlag::Yes,
            merge_available: CsmFlag::Yes,
            hold_available: CsmFlag::Yes,
            ..Default::default()
        }
    }

    /// Request route guidance including EV charge information for the advertised display component.
    fn route_guidance_request() -> StartRouteGuidanceUpdates {
        StartRouteGuidanceUpdates {
            route_guidance_display_component_id: vec![1],
            source_name: CsmFlag::Yes,
            source_supports_route_guidance: CsmFlag::Yes,
            supports_exit_info: CsmFlag::Yes,
            destination_time_zone_offset_minutes: CsmFlag::Yes,
            ev_charge_info: CsmFlag::Yes,
        }
    }

    fn now_playing_album_art_enabled() -> bool {
        std::env::var_os("CATPLAY_NOW_PLAYING").is_some_and(|value| value == "1")
    }

    fn wireless_now_playing_request(include_album_art: bool) -> StartNowPlayingUpdates {
        StartNowPlayingUpdates {
            media_item_attributes: Some(StartNowPlayingUpdatesMediaItemAttributes {
                media_item_title: CsmFlag::Yes,
                media_item_playback_duration_in_milliseconds: CsmFlag::Yes,
                media_item_album_title: CsmFlag::Yes,
                media_item_artist: CsmFlag::Yes,
                media_item_artwork_file_transfer_identifier: if include_album_art {
                    CsmFlag::Yes
                } else {
                    CsmFlag::No
                },
                ..Default::default()
            }),
            playback_attributes: Some(StartNowPlayingUpdatesPlaybackAttributes {
                playback_status: CsmFlag::Yes,
                playback_elapsed_time_in_milliseconds: CsmFlag::Yes,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// The subscription sent after authentication. Over wireless CarPlay only the
    /// text and timing fields are requested by default; artwork file transfers are
    /// opted in only when `CATPLAY_NOW_PLAYING=1` so the iPhone starts no files on
    /// the tunnel otherwise.
    pub fn now_playing_request(identity: &CarPlaySessionIdentity) -> StartNowPlayingUpdates {
        if !identity.over_wireless_carplay {
            return StartNowPlayingUpdates::all();
        }
        Self::wireless_now_playing_request(Self::now_playing_album_art_enabled())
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
            CsmFileTransferEvent::Offer { .. } => {
                // Bind this file transfer to the generation offered by the
                // latest track/artwork-id update while it is still in flight.
                self.cover_art_transfer_epoch = Some(self.cover_art_offer_epoch);
            }
            CsmFileTransferEvent::Completed { data, size, .. } => {
                if self
                    .cover_art_transfer_epoch
                    .is_some_and(|epoch| epoch != self.cover_art_offer_epoch)
                {
                    warn!("Ignoring stale cover art completion at file id {id}");
                    self.cover_art_transfer_epoch = None;
                    return Ok(());
                }
                self.cover_art_transfer_epoch = Some(self.cover_art_offer_epoch);
                let transfer_start = self.cover_art_transfer_start.unwrap_or(Instant::now());
                info!("New cover art with size {size}; took {:?}", Instant::now() - transfer_start);
                self.publish(CarPlayServerSessionEventTx::CoverArt(data));
            }
            CsmFileTransferEvent::Cancelled => {
                if self
                    .cover_art_transfer_epoch
                    .is_some_and(|epoch| epoch != self.cover_art_offer_epoch)
                {
                    warn!("Ignoring stale cover art cancellation at file id {id}");
                    self.cover_art_transfer_epoch = None;
                    return Ok(());
                }
                self.cover_art_transfer_epoch = None;
                warn!("Cover art transfer was cancelled at file id {id}");
                self.publish(CarPlayServerSessionEventTx::CoverArtFailure);
            }
        }
        Ok(())
    }

    async fn respond(&mut self, packet: CsmPacketBox, _handle: CsmClientHandleRef) -> CsmSessionResult<()> {
        if let Some(unknown) = packet.cast::<CsmUnknownPacket>() {
            catplay_carplay::unknown_protocol::record_id_with_bytes(
                "iap2",
                "message_id",
                u64::from(unknown.id()),
                unknown.payload(),
            );
        }
        if self.should_log_packet(&packet) {
            debug!("Received from iPhone @ {:?}: {:?}", Instant::now() - self.start, packet);
        }

        // if let Some(_) = packet.cast::<IdentificationAccepted>() {
        //     _handle.send(&PowerSourceUpdate {
        //         available_current_for_device: Some(1000),
        //         device_battery_should_charge_if_power_is_present: Some(true),
        //     })?;
        // }

        if self.identity.wants_call_state && let Some(call) = packet.cast::<CallStateUpdate>() {
            self.publish(CarPlayServerSessionEventTx::CallStateUpdate(call.clone()));
        }

        if let Some(np) = packet.cast::<NowPlayingUpdate>() {
            self.on_now_playing(np.clone());
        }

        if self.identity.wants_device_time && let Some(time) = packet.cast::<DeviceTimeUpdate>() {
            self.publish(CarPlayServerSessionEventTx::DeviceTimeUpdate(time.clone()));
        }

        if self.identity.wants_telemetry {
            if let Some(power) = packet.cast::<PowerUpdate>() {
                self.publish(CarPlayServerSessionEventTx::PowerUpdate(power.clone()));
            }
            if let Some(comms) = packet.cast::<CommunicationsUpdate>() {
                self.publish(CarPlayServerSessionEventTx::CommunicationsUpdate(comms.clone()));
            }
            if let Some(route) = packet.cast::<RouteGuidanceUpdate>() {
                self.publish(CarPlayServerSessionEventTx::RouteGuidanceUpdate(route.clone()));
            }
            if let Some(maneuver) = packet.cast::<RouteGuidanceManeuverInformation>() {
                self.publish(CarPlayServerSessionEventTx::RouteGuidanceManeuverInformation(maneuver.clone()));
            }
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
                _handle.send(&Self::now_playing_request(&self.identity))?;
            }
            if self.identity.wants_call_state {
                _handle.send(&Self::call_state_request())?;
            }
            if self.identity.wants_telemetry {
                _handle.send(&Self::power_request())?;
                _handle.send(&Self::communications_request())?;
                _handle.send(&Self::route_guidance_request())?;
            }
        }

        if ClientSessionHelper::handle_auth(self.mfi.clone(), &packet, _handle.clone()).await? {
            debug!("Handled auth");
            return Ok(());
        }

        let mut accepted = false;
        let mut responded_to_wifi = false;

        if ClientSessionHelper::handle_id(
            &packet,
            _handle.clone(),
            &mut accepted,
            &mut self.id,
            &mut self.identification_retried,
        ).await? {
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
        fn sent(&self) -> Vec<String> {
            self.sent.lock().unwrap().clone()
        }
        fn clear(&self) {
            self.sent.lock().unwrap().clear();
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
        fn send(&self, packet: &dyn catplay_csm::decoder::AsCsmPacket) -> CsmSessionResult<()> {
            let packet = packet.as_csm();
            let mut sent = self.sent.lock().unwrap();
            if packet.cast::<GPRMCDataStatusValuesNotification>().is_some() {
                sent.push("GPRMC".into());
            } else if let Some(nmea) = packet.cast::<LocationInformation>() {
                sent.extend(nmea.nmea_sentence.iter().cloned());
            } else if packet.cast::<StartPowerUpdates>().is_some() {
                sent.push("StartPowerUpdates".into());
            } else if packet.cast::<StartCommunicationsUpdates>().is_some() {
                sent.push("StartCommunicationsUpdates".into());
            } else if packet.cast::<StartRouteGuidanceUpdates>().is_some() {
                sent.push("StartRouteGuidanceUpdates".into());
            } else if packet.cast::<StartNowPlayingUpdates>().is_some() {
                sent.push("StartNowPlayingUpdates".into());
            } else if packet.cast::<StartCallStateUpdates>().is_some() {
                sent.push("StartCallStateUpdates".into());
            } else {
                sent.push("other".into());
            }
            Ok(())
        }
        fn send_all(&self, packets: &[CsmPacketBox]) -> CsmSessionResult<()> {
            for packet in packets {
                self.send(packet)?;
            }
            Ok(())
        }
        fn send_file_reserve(&self) -> Option<u8> { None }
        fn send_file(&self, _file_id: u8, _file_type: u16, _setup_data: &[u8], _source: Vec<u8>) {}
    }

    fn test_session(has_gps: bool) -> (CarPlayServerSession, mpsc::UnboundedSender<CarPlayServerSessionEventRx>, mpsc::UnboundedReceiver<CarPlayServerSessionEventTx>) {
        CarPlayServerSession::new(None, CarPlaySessionIdentity { has_gps, ..Default::default() })
    }

    fn respond(session: &mut CarPlayServerSession, packet: impl Into<CsmPacketBox>, handle: CsmClientHandleRef) {
        futures::executor::block_on(session.respond(packet.into(), handle)).expect("respond");
    }

    fn start_location_request(gpgga: CsmFlag, gprmc: CsmFlag, satellites: CsmFlag, speed: CsmFlag) -> StartLocationInformation {
        StartLocationInformation {
            global_positioning_system_fix_data: gpgga,
            recommended_minimum_specific_gps_transit_data: gprmc,
            gps_satellites_in_view: satellites,
            vehicle_speed_data: speed,
            ..Default::default()
        }
    }

    fn next_event(ev_rx: &mut mpsc::UnboundedReceiver<CarPlayServerSessionEventTx>) -> Option<CarPlayServerSessionEventTx> {
        // An empty but still-open channel yields Err(TryRecvError::Empty);
        // Ok(None) only means closed and drained.
        match ev_rx.try_next() {
            Ok(event) => event,
            Err(_) => None,
        }
    }

    fn assert_start_event(ev_rx: &mut mpsc::UnboundedReceiver<CarPlayServerSessionEventTx>, gpgga: CsmFlag, gprmc: CsmFlag) {
        match next_event(ev_rx) {
            Some(CarPlayServerSessionEventTx::StartLocationInformation(start)) => {
                assert_eq!(start.global_positioning_system_fix_data, gpgga);
                assert_eq!(start.recommended_minimum_specific_gps_transit_data, gprmc);
            }
            _ => panic!("expected StartLocationInformation event"),
        }
    }

    fn assert_stop_event(ev_rx: &mut mpsc::UnboundedReceiver<CarPlayServerSessionEventTx>) {
        match next_event(ev_rx) {
            Some(CarPlayServerSessionEventTx::StopLocationInformat(_)) => {}
            _ => panic!("expected StopLocationInformation event"),
        }
    }

    fn assert_no_event(ev_rx: &mut mpsc::UnboundedReceiver<CarPlayServerSessionEventTx>) {
        assert!(next_event(ev_rx).is_none(), "unexpected session event");
    }

    fn feed_nmea(session: &mut CarPlayServerSession, handle: CsmClientHandleRef, sentences: &[&str]) {
        let packet = LocationInformation { nmea_sentence: sentences.iter().map(|s| (*s).to_owned()).collect() };
        session.on_event(CarPlayServerSessionEventRx::FeedGpsNmea(packet), handle);
    }

    fn feed_gprmc(session: &mut CarPlayServerSession, handle: CsmClientHandleRef) {
        let packet = GPRMCDataStatusValuesNotification {
            gprmc_data_status_value_a: CsmFlag::Yes,
            gprmc_data_status_value_v: CsmFlag::Yes,
            gprmc_data_status_value_x: CsmFlag::No,
        };
        session.on_event(CarPlayServerSessionEventRx::FeedGpsGprmc(packet), handle);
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
    fn identification_retries_once_per_start_and_preserves_unrejected_fields() {
        let (mut session, _tx, _rx) = test_session(false);
        let handle = FakeHandle::new();
        let reject_name = || IdentificationRejected {
            name: CsmFlag::Yes,
            ..Default::default()
        };
        let original = session.identity.clone();
        assert_eq!(session.id.name.as_ref(), Some(&original.name));
        assert_eq!(session.id.maximum_current_drawn_from_device, Some(0));
        assert_eq!(session.id.current_language.as_deref(), Some("en"));

        respond(&mut session, StartIdentification::default(), handle.clone());
        respond(&mut session, reject_name(), handle.clone());
        assert!(session.id.name.is_none());
        assert_eq!(session.id.model_identifier.as_ref(), Some(&original.model_identifier));
        assert_eq!(handle.sent().len(), 2);

        let repeated = futures::executor::block_on(session.respond(reject_name().into(), handle.clone()));
        assert!(repeated.is_err());
        assert_eq!(handle.sent().len(), 2);

        respond(&mut session, StartIdentification::default(), handle.clone());
        respond(&mut session, reject_name(), handle.clone());
        assert_eq!(handle.sent().len(), 4);
        assert_eq!(CarPlayServerSession::id(&original).name, Some(original.name));
    }

    #[test]
    fn call_state_is_subscribed_and_published_only_when_wanted() {
        let request = CarPlayServerSession::call_state_request();
        assert_eq!(request.status, CsmFlag::Yes);
        assert_eq!(request.remote_id, CsmFlag::No);
        assert_eq!(request.address_book_id, CsmFlag::No);

        for wants_call_state in [false, true] {
            let identity = CarPlaySessionIdentity { wants_call_state, ..Default::default() };
            let (mut session, _tx, mut rx) = CarPlayServerSession::new(None, identity);
            let handle = FakeHandle::new();
            respond(&mut session, AuthenticationSucceeded::default(), handle.clone());
            assert_eq!(handle.sent().len(), usize::from(wants_call_state));
            respond(&mut session, CallStateUpdate::default(), handle.clone());
            let published = matches!(next_event(&mut rx), Some(CarPlayServerSessionEventTx::CallStateUpdate(_)));
            assert_eq!(published, wants_call_state);
        }
    }

    #[test]
    fn telemetry_updates_are_declared_subscribed_and_published_only_when_wanted() {
        let location = LocationInformation {
            nmea_sentence: vec!["$GPGGA,123519,4807.038,N,01131.000,E,1,08,0.9,545.4,M,46.9,M,,*43".into()],
        };
        for wants_telemetry in [false, true] {
            let identity = CarPlaySessionIdentity {
                over_wireless_carplay: true,
                wants_telemetry,
                ..Default::default()
            };
            let id = CarPlayServerSession::id(&identity);
            for packet_id in [
                PowerUpdate::PACKET_ID,
                CommunicationsUpdate::PACKET_ID,
                RouteGuidanceUpdate::PACKET_ID,
                RouteGuidanceManeuverInformation::PACKET_ID,
            ] {
                assert_eq!(id.wants_rx(packet_id), wants_telemetry, "packet {packet_id:#x}");
            }
            assert_eq!(!id.route_guidance_display_component.is_empty(), wants_telemetry);

            let (mut session, _tx, mut rx) = CarPlayServerSession::new(None, identity);
            let handle = FakeHandle::new();
            respond(&mut session, AuthenticationSucceeded::default(), handle.clone());
            let sent = handle.sent();
            if wants_telemetry {
                assert_eq!(
                    sent,
                    vec![
                        "StartPowerUpdates".to_string(),
                        "StartCommunicationsUpdates".to_string(),
                        "StartRouteGuidanceUpdates".to_string(),
                    ]
                );
            } else {
                assert!(sent.is_empty(), "telemetry subscriptions are off by default");
            }

            respond(
                &mut session,
                PowerUpdate {
                    battery_charge_level: Some(42),
                    ..Default::default()
                },
                handle.clone(),
            );
            let powered = next_event(&mut rx);
            assert_eq!(
                matches!(powered, Some(CarPlayServerSessionEventTx::PowerUpdate(_))),
                wants_telemetry
            );

            respond(
                &mut session,
                CommunicationsUpdate {
                    carrier_name: Some("Synthetic Carrier".into()),
                    ..Default::default()
                },
                handle.clone(),
            );
            let comms = next_event(&mut rx);
            assert_eq!(
                matches!(comms, Some(CarPlayServerSessionEventTx::CommunicationsUpdate(_))),
                wants_telemetry
            );

            // LocationInformation is car->phone: a phone-sent packet must not fabricate a fix.
            respond(&mut session, location.clone(), handle.clone());
            assert_no_event(&mut rx);

            respond(
                &mut session,
                RouteGuidanceUpdate {
                    destination_name: Some("Synthetic Destination".into()),
                    ..Default::default()
                },
                handle.clone(),
            );
            let route = next_event(&mut rx);
            assert_eq!(
                matches!(route, Some(CarPlayServerSessionEventTx::RouteGuidanceUpdate(_))),
                wants_telemetry
            );

            respond(
                &mut session,
                RouteGuidanceManeuverInformation {
                    index: 1,
                    maneuver_description: Some("Synthetic maneuver".into()),
                    ..Default::default()
                },
                handle,
            );
            let maneuver = next_event(&mut rx);
            assert_eq!(
                matches!(
                    maneuver,
                    Some(CarPlayServerSessionEventTx::RouteGuidanceManeuverInformation(_))
                ),
                wants_telemetry
            );
            assert_no_event(&mut rx);
        }
    }

    #[test]
    fn telemetry_taps_car_to_phone_nmea_command_only_when_wanted() {
        let gpgga = location::SyntheticGnssFix::synthetic_test_fixture()
            .to_gpgga_sentence()
            .unwrap();
        for wants_telemetry in [false, true] {
            let (mut session, _tx, mut rx) = CarPlayServerSession::new(
                None,
                CarPlaySessionIdentity {
                    has_gps: true,
                    wants_telemetry,
                    ..Default::default()
                },
            );
            feed_nmea(&mut session, FakeHandle::new(), &[gpgga.as_str()]);
            let tapped = next_event(&mut rx);
            assert_eq!(
                matches!(tapped, Some(CarPlayServerSessionEventTx::LocationInformation(_))),
                wants_telemetry
            );
        }
    }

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

    #[test]
    fn telemetry_packets_are_never_packet_debug_logged() {
        let _ = log::set_boxed_logger(Box::new(LogCapture));
        log::set_max_level(log::LevelFilter::Debug);

        let (session, _tx, _rx) = test_session(false);
        let private = [
            CsmPacketBox::from(PowerUpdate::default()),
            CsmPacketBox::from(CommunicationsUpdate::default()),
            CsmPacketBox::from(LocationInformation {
                nmea_sentence: vec!["$GPGGA,123519,4807.038,N,01131.000,E,1,08,0.9,545.4,M,46.9,M,,*43".into()],
            }),
            CsmPacketBox::from(RouteGuidanceUpdate::default()),
            CsmPacketBox::from(RouteGuidanceManeuverInformation::default()),
            CsmPacketBox::from(AccessoryWiFiConfigurationInformation {
                wifi_ssid: "Synthetic Secret Wi-Fi SSID".into(),
                passphrase: Some("Synthetic Secret Wi-Fi Passphrase".into()),
                ..Default::default()
            }),
            CsmPacketBox::from(AuthenticationResponse {
                authentication_response: vec![0x42; 32].into(),
            }),
        ];
        for packet in private {
            assert!(!session.should_log_packet(&packet));
        }
        assert!(session.should_log_packet(&CsmPacketBox::from(StartIdentification::default())));

        let (mut session, _tx, _rx) = test_session(false);
        let handle = FakeHandle::new();
        respond(
            &mut session,
            CommunicationsUpdate {
                carrier_name: Some("Synthetic Secret Carrier".into()),
                ..Default::default()
            },
            handle.clone(),
        );
        respond(
            &mut session,
            RouteGuidanceUpdate {
                destination_name: Some("Synthetic Secret Destination".into()),
                current_road_name: Some("Synthetic Secret Road".into()),
                ..Default::default()
            },
            handle.clone(),
        );
        respond(
            &mut session,
            RouteGuidanceManeuverInformation {
                index: 1,
                maneuver_description: Some("Synthetic Secret Maneuver".into()),
                ..Default::default()
            },
            handle.clone(),
        );
        respond(
            &mut session,
            AccessoryWiFiConfigurationInformation {
                wifi_ssid: "Synthetic Secret Wi-Fi SSID".into(),
                passphrase: Some("Synthetic Secret Wi-Fi Passphrase".into()),
                ..Default::default()
            },
            handle,
        );
        let logs = CAPTURED_LOGS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for private in [
            "Synthetic Secret Carrier",
            "Synthetic Secret Destination",
            "Synthetic Secret Road",
            "Synthetic Secret Maneuver",
            "Synthetic Secret Wi-Fi SSID",
            "Synthetic Secret Wi-Fi Passphrase",
            "4807.038",
        ] {
            assert!(
                !logs.iter().any(|line| line.contains(private)),
                "packet debug log leaked {private}"
            );
        }
    }

    fn tunnel_identity() -> CarPlaySessionIdentity {
        CarPlaySessionIdentity {
            over_wireless_carplay: true,
            wants_now_playing: true,
            ..Default::default()
        }
    }

    fn artwork_track(title: &str, transfer_id: Option<u8>) -> NowPlayingUpdate {
        NowPlayingUpdate {
            media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
                media_item_title: Some(title.into()),
                media_item_artwork_file_transfer_identifier: transfer_id,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn drain_events(rx: &mut mpsc::UnboundedReceiver<CarPlayServerSessionEventTx>) -> Vec<CarPlayServerSessionEventTx> {
        let mut events = Vec::new();
        while let Some(event) = next_event(rx) {
            events.push(event);
        }
        events
    }

    #[test]
    fn partial_updates_preserve_offer_and_stale_completions_are_ignored() {
        let (mut session, _tx, mut rx) = CarPlayServerSession::new(None, tunnel_identity());
        let handle = FakeHandle::new();
        let jpeg = vec![0xff, 0xd8, 0xff, 0xe0, 1, 2, 3];

        session.on_now_playing(artwork_track("Synthetic A", Some(129)));
        let events = drain_events(&mut rx);
        assert!(matches!(
            events.iter().filter(|e| matches!(e, CarPlayServerSessionEventTx::CoverArtInvalidated)).count(),
            1
        ));
        let offer = CsmFileTransferEvent::Offer {
            size: jpeg.len() as u64,
            file_type: 1,
            setup_data: Vec::new(),
        };
        futures::executor::block_on(session.on_file_event(129, offer, handle.clone())).unwrap();
        let completed = CsmFileTransferEvent::Completed {
            data: jpeg.clone(),
            size: jpeg.len() as u64,
            file_type: 1,
            setup_data: Vec::new(),
        };
        futures::executor::block_on(session.on_file_event(129, completed, handle.clone())).unwrap();
        let events = drain_events(&mut rx);
        assert!(events.iter().any(|e| matches!(e, CarPlayServerSessionEventTx::CoverArt(bytes) if bytes == &jpeg)));

        // Repeat of the same metadata/artwork id is not a new offer.
        session.on_now_playing(artwork_track("Synthetic A", Some(129)));
        let events = drain_events(&mut rx);
        assert!(!events.iter().any(|e| matches!(e, CarPlayServerSessionEventTx::CoverArtInvalidated)));

        // New track reusing the same transfer id: old completion is stale.
        session.on_now_playing(artwork_track("Synthetic B", Some(129)));
        let events = drain_events(&mut rx);
        assert!(events.iter().any(|e| matches!(e, CarPlayServerSessionEventTx::CoverArtInvalidated)));
        let stale = CsmFileTransferEvent::Completed {
            data: jpeg.clone(),
            size: jpeg.len() as u64,
            file_type: 1,
            setup_data: Vec::new(),
        };
        futures::executor::block_on(session.on_file_event(129, stale, handle.clone())).unwrap();
        let events = drain_events(&mut rx);
        assert!(!events.iter().any(|e| matches!(e, CarPlayServerSessionEventTx::CoverArt(_))));

        // A fresh offer binds the new generation and completion is accepted.
        let offer = CsmFileTransferEvent::Offer {
            size: jpeg.len() as u64,
            file_type: 1,
            setup_data: Vec::new(),
        };
        futures::executor::block_on(session.on_file_event(129, offer, handle.clone())).unwrap();
        let next = CsmFileTransferEvent::Completed {
            data: jpeg.clone(),
            size: jpeg.len() as u64,
            file_type: 1,
            setup_data: Vec::new(),
        };
        futures::executor::block_on(session.on_file_event(129, next, handle)).unwrap();
        let events = drain_events(&mut rx);
        assert!(events.iter().any(|e| matches!(e, CarPlayServerSessionEventTx::CoverArt(bytes) if bytes == &jpeg)));
    }

    #[test]
    fn tunnel_declares_wireless_carplay_without_wifi_credentials() {
        let identity = tunnel_identity();
        assert_eq!(
            CarPlayServerSession::id(&identity)
                .wireless_car_play_transport_component
                .len(),
            1
        );
        assert!(CarPlayServerSession::wifi(&identity).is_none());
        assert!(
            CarPlayServerSession::id(&CarPlaySessionIdentity::default())
                .wireless_car_play_transport_component
                .is_empty()
        );
    }

    #[test]
    fn tunnel_subscribes_to_text_and_timing_only() {
        let request = CarPlayServerSession::now_playing_request(&tunnel_identity());
        let item = request.media_item_attributes.expect("media item");
        assert_eq!(item.media_item_title, CsmFlag::Yes);
        assert_eq!(item.media_item_artist, CsmFlag::Yes);
        assert_eq!(item.media_item_album_title, CsmFlag::Yes);
        assert_eq!(item.media_item_artwork_file_transfer_identifier, CsmFlag::No);
        assert_eq!(item.media_item_persistent_identifier, CsmFlag::No);
        let playback = request.playback_attributes.expect("playback");
        assert_eq!(playback.playback_status, CsmFlag::Yes);
        assert_eq!(playback.playback_app_name, CsmFlag::No);

        let enabled = CarPlayServerSession::wireless_now_playing_request(true);
        assert_eq!(
            enabled
                .media_item_attributes
                .expect("media item")
                .media_item_artwork_file_transfer_identifier,
            CsmFlag::Yes
        );
        let disabled = CarPlayServerSession::wireless_now_playing_request(false);
        assert_eq!(
            disabled
                .media_item_attributes
                .expect("media item")
                .media_item_artwork_file_transfer_identifier,
            CsmFlag::No
        );
    }

    #[test]
    fn delta_is_published_unmerged_before_the_merged_state_and_drop_closes_the_channel() {
        let (mut session, _tx, mut rx) = CarPlayServerSession::new(None, tunnel_identity());
        let titled = |title: Option<&str>| NowPlayingUpdate {
            media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
                media_item_title: title.map(Into::into),
                ..Default::default()
            }),
            ..Default::default()
        };
        session.on_now_playing(titled(Some("synthetic")));
        session.on_now_playing(titled(None));
        for expected_delta in [true, false] {
            match next_event(&mut rx) {
                Some(CarPlayServerSessionEventTx::NowPlayingDelta(u)) => {
                    assert_eq!(u.media_item_attributes.unwrap().media_item_title.is_some(), expected_delta);
                }
                _ => panic!("expected delta"),
            }
            assert!(matches!(
                next_event(&mut rx),
                Some(CarPlayServerSessionEventTx::NowPlayingMerged(_))
            ));
        }
        drop(session);
        assert!(matches!(rx.try_next(), Ok(None)));
    }

    #[test]
    fn device_time_is_declared_and_published_only_when_wanted() {
        use catplay_csm::decoder::CsmPacketRegistry;

        let registry = CsmPacketRegistry::static_registry();
        let update = DeviceTimeUpdate {
            seconds_since_reference_date: 1_767_225_600,
            time_zone_offset_minutes: -300,
            daylight_savings_offset_minutes: 60,
        };
        let bytes = registry.encode(&CsmPacketBox::from(update)).expect("encode");
        for wants_device_time in [false, true] {
            let identity = CarPlaySessionIdentity { wants_device_time, ..tunnel_identity() };
            let declared = CarPlayServerSession::id(&identity).messages_received_from_device;
            let expected = IdentificationInformation::pack_ids(&[DeviceTimeUpdate::PACKET_ID]);
            assert_eq!(declared.windows(expected.len()).any(|id| id == &expected[..]), wants_device_time);

            let (mut session, _tx, mut rx) = CarPlayServerSession::new(None, identity);
            respond(&mut session, registry.decode(&bytes).expect("decode"), FakeHandle::new());
            match next_event(&mut rx) {
                Some(CarPlayServerSessionEventTx::DeviceTimeUpdate(time)) => {
                    assert!(wants_device_time);
                    assert_eq!(time.seconds_since_reference_date, 1_767_225_600);
                    assert_eq!(time.time_zone_offset_minutes, -300);
                    assert_eq!(time.daylight_savings_offset_minutes, 60);
                }
                None => assert!(!wants_device_time),
                _ => panic!("unexpected event"),
            }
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
    fn gprmc_feed_requires_subscription_and_request() {
        let (mut session, _feed_tx, mut ev_rx) = test_session(true);
        let handle = FakeHandle::new();
        let handle_ref: CsmClientHandleRef = handle.clone();

        feed_gprmc(&mut session, handle_ref.clone());
        assert!(handle.sent().is_empty(), "not subscribed");

        respond(&mut session, start_location_request(CsmFlag::Yes, CsmFlag::No, CsmFlag::No, CsmFlag::No), handle_ref.clone());
        assert_start_event(&mut ev_rx, CsmFlag::Yes, CsmFlag::No);
        feed_gprmc(&mut session, handle_ref.clone());
        assert!(handle.sent().is_empty(), "subscribed but GPRMC not requested");

        respond(&mut session, start_location_request(CsmFlag::No, CsmFlag::Yes, CsmFlag::No, CsmFlag::No), handle_ref.clone());
        assert_start_event(&mut ev_rx, CsmFlag::No, CsmFlag::Yes);
        feed_gprmc(&mut session, handle_ref);
        assert_eq!(handle.sent(), vec!["GPRMC".to_string()]);
    }

    #[test]
    fn start_location_packet_subscribes_only_requested_supported_sentences() {
        let (mut session, _feed_tx, mut ev_rx) = test_session(true);
        let handle = FakeHandle::new();
        let handle_ref: CsmClientHandleRef = handle.clone();

        let fix = location::SyntheticGnssFix::synthetic_test_fixture();
        let gprmc = fix.to_gprmc_sentence().unwrap();
        let gpgga = fix.to_gpgga_sentence().unwrap();

        // GPGGA plus unsupported categories requested; GPRMC is not.
        respond(&mut session, start_location_request(CsmFlag::Yes, CsmFlag::No, CsmFlag::Yes, CsmFlag::Yes), handle_ref.clone());

        assert!(session.gps_sub);
        assert!(session.gps_wants_gpgga);
        assert!(!session.gps_wants_gprmc);
        assert_start_event(&mut ev_rx, CsmFlag::Yes, CsmFlag::No);

        feed_gprmc(&mut session, handle_ref.clone());
        assert!(handle.sent().is_empty(), "unrequested GPRMC must not be forwarded");

        feed_nmea(&mut session, handle_ref.clone(), &[gpgga.as_str()]);
        assert_eq!(handle.sent(), vec![gpgga.clone()]);

        // A mixed packet still delivers the requested sentence.
        feed_nmea(&mut session, handle_ref, &[gprmc.as_str(), gpgga.as_str()]);
        assert_eq!(handle.sent(), vec![gpgga.clone(), gpgga]);
    }

    #[test]
    fn start_location_packet_with_only_unsupported_sentences_does_not_subscribe() {
        let (mut session, _feed_tx, mut ev_rx) = test_session(true);
        let handle = FakeHandle::new();
        let handle_ref: CsmClientHandleRef = handle.clone();
        let gpgga = location::SyntheticGnssFix::synthetic_test_fixture().to_gpgga_sentence().unwrap();

        // Satellites/speed have no NMEA source wired here; requesting only
        // those must not subscribe or publish.
        respond(&mut session, start_location_request(CsmFlag::No, CsmFlag::No, CsmFlag::Yes, CsmFlag::Yes), handle_ref.clone());

        assert!(!session.gps_sub);
        assert!(!session.gps_wants_gpgga);
        assert!(!session.gps_wants_gprmc);
        assert_no_event(&mut ev_rx);

        feed_nmea(&mut session, handle_ref, &[gpgga.as_str()]);
        assert!(handle.sent().is_empty());
    }

    #[test]
    fn stop_location_packet_clears_subscription_and_allows_resubscribe() {
        let (mut session, _feed_tx, mut ev_rx) = test_session(true);
        let handle = FakeHandle::new();
        let handle_ref: CsmClientHandleRef = handle.clone();
        let fix = location::SyntheticGnssFix::synthetic_test_fixture();
        let gprmc = fix.to_gprmc_sentence().unwrap();
        let gpgga = fix.to_gpgga_sentence().unwrap();

        respond(&mut session, start_location_request(CsmFlag::Yes, CsmFlag::Yes, CsmFlag::No, CsmFlag::No), handle_ref.clone());
        assert!(session.gps_sub);
        assert_start_event(&mut ev_rx, CsmFlag::Yes, CsmFlag::Yes);

        respond(&mut session, StopLocationInformation::default(), handle_ref.clone());
        assert!(!session.gps_sub);
        assert!(!session.gps_wants_gpgga);
        assert!(!session.gps_wants_gprmc);
        assert_stop_event(&mut ev_rx);

        feed_nmea(&mut session, handle_ref.clone(), &[gpgga.as_str(), gprmc.as_str()]);
        feed_gprmc(&mut session, handle_ref.clone());
        assert!(handle.sent().is_empty(), "stopped session must not forward");

        // A later Start subscribes again from the new request.
        respond(&mut session, start_location_request(CsmFlag::No, CsmFlag::Yes, CsmFlag::No, CsmFlag::No), handle_ref.clone());
        assert!(session.gps_sub);
        assert!(!session.gps_wants_gpgga);
        assert!(session.gps_wants_gprmc);
        assert_start_event(&mut ev_rx, CsmFlag::No, CsmFlag::Yes);
        feed_gprmc(&mut session, handle_ref);
        assert_eq!(handle.sent(), vec!["GPRMC".to_string()]);
    }

    #[test]
    fn start_location_packet_is_ignored_without_gps_capability() {
        let (mut session, _feed_tx, mut ev_rx) = test_session(false);
        let handle = FakeHandle::new();
        let handle_ref: CsmClientHandleRef = handle.clone();
        let gpgga = location::SyntheticGnssFix::synthetic_test_fixture().to_gpgga_sentence().unwrap();

        respond(&mut session, start_location_request(CsmFlag::Yes, CsmFlag::Yes, CsmFlag::No, CsmFlag::No), handle_ref.clone());

        assert!(!session.gps_sub);
        assert_no_event(&mut ev_rx);
        feed_nmea(&mut session, handle_ref, &[gpgga.as_str()]);
        assert!(handle.sent().is_empty());
    }

    #[test]
    fn mixed_nmea_packet_filters_individual_sentences_preserving_order() {
        let (mut session, _feed_tx, mut ev_rx) = test_session(true);
        let handle = FakeHandle::new();
        let handle_ref: CsmClientHandleRef = handle.clone();
        let fix = location::SyntheticGnssFix::synthetic_test_fixture();
        let gprmc = fix.to_gprmc_sentence().unwrap();
        let gpgga = fix.to_gpgga_sentence().unwrap();

        // Both requested: mixed order is preserved exactly.
        respond(&mut session, start_location_request(CsmFlag::Yes, CsmFlag::Yes, CsmFlag::No, CsmFlag::No), handle_ref.clone());
        assert_start_event(&mut ev_rx, CsmFlag::Yes, CsmFlag::Yes);
        feed_nmea(&mut session, handle_ref.clone(), &[gprmc.as_str(), gpgga.as_str(), gprmc.as_str()]);
        assert_eq!(handle.sent(), vec![gprmc.clone(), gpgga.clone(), gprmc.clone()]);

        // Narrow to GPRMC: mixed packet delivers only GPRMC values, in order.
        respond(&mut session, start_location_request(CsmFlag::No, CsmFlag::Yes, CsmFlag::No, CsmFlag::No), handle_ref.clone());
        assert_start_event(&mut ev_rx, CsmFlag::No, CsmFlag::Yes);
        handle.clear();
        feed_nmea(&mut session, handle_ref.clone(), &[gpgga.as_str(), gprmc.as_str(), gpgga.as_str(), gprmc.as_str()]);
        assert_eq!(handle.sent(), vec![gprmc.clone(), gprmc.clone()]);

        // Reverse request: only GPGGA.
        respond(&mut session, start_location_request(CsmFlag::Yes, CsmFlag::No, CsmFlag::No, CsmFlag::No), handle_ref.clone());
        assert_start_event(&mut ev_rx, CsmFlag::Yes, CsmFlag::No);
        handle.clear();
        feed_nmea(&mut session, handle_ref, &[gprmc.as_str(), gpgga.as_str()]);
        assert_eq!(handle.sent(), vec![gpgga]);
    }

    #[test]
    fn mixed_nmea_packet_drops_invalid_and_unsupported_sentences_only() {
        let (mut session, _feed_tx, mut ev_rx) = test_session(true);
        let handle = FakeHandle::new();
        let handle_ref: CsmClientHandleRef = handle.clone();
        let fix = location::SyntheticGnssFix::synthetic_test_fixture();
        let gprmc = fix.to_gprmc_sentence().unwrap();
        let gpgga = fix.to_gpgga_sentence().unwrap();
        let gpgsv = location::with_checksum("GPGSV,1,1,01,01,00,000,00");
        let invalid = "$GPRMC,broken*00";

        respond(&mut session, start_location_request(CsmFlag::Yes, CsmFlag::Yes, CsmFlag::No, CsmFlag::No), handle_ref.clone());
        assert_start_event(&mut ev_rx, CsmFlag::Yes, CsmFlag::Yes);

        // Invalid and unsupported values are dropped without discarding the
        // valid requested sentences around them.
        feed_nmea(&mut session, handle_ref.clone(), &[invalid, gpgga.as_str(), gpgsv.as_str(), gprmc.as_str()]);
        assert_eq!(handle.sent(), vec![gpgga.clone(), gprmc]);

        handle.clear();
        feed_nmea(&mut session, handle_ref.clone(), &[invalid, gpgsv.as_str()]);
        assert!(handle.sent().is_empty(), "no requested supported sentence remains");

        feed_nmea(&mut session, handle_ref, &[]);
        assert!(handle.sent().is_empty(), "empty NMEA packet is not forwarded");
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

    #[test]
    fn unsupported_nmea_type_key_never_leaks_sentence_payload() {
        assert_eq!(nmea_sentence_type_key("GPVTG"), "GPVTG");
        assert_eq!(nmea_sentence_type_key("GPVTG,4812.34,N,01131.00,E"), "invalid_type");
        assert_eq!(nmea_sentence_type_key("gpvtg"), "invalid_type");
        assert_eq!(nmea_sentence_type_key("GP12"), "invalid_type");
    }
}

#[cfg(all(feature = "usb-host-system-mux", target_os = "linux"))]
pub use host_wired::HostWiredStatus;
#[cfg(all(feature = "usb-host-system-mux", target_os = "linux"))]
pub(crate) use host_wired::{HostWiredHandshake, HostWiredSession};
