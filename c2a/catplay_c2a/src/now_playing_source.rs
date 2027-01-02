//! Producer for [`crate::now_playing`], [`crate::device_time`] and the passive telemetry stores:
//! one iAP2 session tunnelled over wireless CarPlay.
//!
//! With `CATPLAY_NOW_PLAYING=1` the same session also feeds the passive call state, whose call-end
//! transition ramps resuming music. With `CATPLAY_TELEMETRY=1` the session additionally feeds the
//! power, communications, NMEA location and route guidance stores.
//!
//! Location is car-to-phone NMEA: it is only accepted from the car-facing
//! [`catplay_carplay_rx_gadget::CarPlayServerSessionEventRx::FeedGpsNmea`] command path, never from
//! phone iAP2 packets. No production car-side NMEA producer is wired yet (issue #1189), so
//! [`location_snapshot`] stays `None` on live tunnels until one is connected.
//!
//! Off unless `CATPLAY_NOW_PLAYING=1`, `CATPLAY_DEVICE_TIME=1`, `CATPLAY_SYNC_OS_CLOCK=1` or
//! `CATPLAY_TELEMETRY=1`, because it adds a session towards the iPhone that has not been qualified on
//! hardware. Each iAP2 session owns its own stores, so a late end of an old session cannot clear a
//! newer one's data. Nothing here logs metadata, carrier text, location or destination text.

use std::{
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::Duration,
};

use catplay_csm::msg::{
    CommunicationsUpdate, DeviceTimeUpdate, LocationInformation, PowerUpdate, RouteGuidanceManeuverInformation,
    RouteGuidanceUpdate,
};

use catplay_carplay::call_state::CallStateStore;
use catplay_carplay::comms_status::{CommsStatusReader, CommsStatusSnapshot, CommsStatusStore};
use catplay_carplay::device_time::{DeviceTimeReader, DeviceTimeSnapshot, DeviceTimeStore};
use catplay_carplay::location_nmea::{sentence_reports_no_fix, LocationFix, NmeaReader, NmeaStore};
use catplay_carplay::now_playing::{NowPlayingReader, NowPlayingSnapshot, NowPlayingStore, STALE_AFTER};
use catplay_carplay::power_status::{PowerStatusReader, PowerStatusSnapshot, PowerStatusStore};
use catplay_carplay::route_guidance::{RouteGuidanceReader, RouteGuidanceSnapshot, RouteGuidanceStore};
use catplay_carplay_rx_gadget::{CarPlayServerSession, CarPlayServerSessionEventTx, CarPlaySessionIdentity};
use catplay_iap2_client::CsmSessionBox;
use catplay_mfi::MfiDeficeRef;
use catplay_util::{mpsc, spawn};
use futures::StreamExt;

use crate::os_clock::{self, OsClock};
use crate::proxy::call_end_fade::CallEndSignal;

const CONFIRM_PERIOD: Duration = Duration::from_secs(STALE_AFTER.as_secs() / 3);

pub(crate) fn enabled() -> bool {
    std::env::var_os("CATPLAY_NOW_PLAYING").is_some_and(|value| value == "1")
}

pub(crate) fn device_time_enabled() -> bool {
    std::env::var_os("CATPLAY_DEVICE_TIME").is_some_and(|value| value == "1") || os_clock::from_env().is_some()
}

pub(crate) fn telemetry_enabled() -> bool {
    std::env::var_os("CATPLAY_TELEMETRY").is_some_and(|value| value == "1")
}

/// The current session's Now Playing metadata, or an empty snapshot while
/// `CATPLAY_NOW_PLAYING=1` is off or no metadata is known. Safe for the Web UI
/// telemetry summary; track text is never logged.
pub fn now_playing_snapshot() -> NowPlayingSnapshot {
    if enabled() {
        NowPlayingHub::shared().snapshot()
    } else {
        NowPlayingSnapshot::default()
    }
}

/// The paired phone's clock, or `None` until the current session has sent one.
pub fn device_time_snapshot() -> Option<DeviceTimeSnapshot> {
    DeviceTimeHub::shared().snapshot()
}

/// The current session's phone power status, or an empty snapshot once it ends.
pub fn power_status_snapshot() -> PowerStatusSnapshot {
    TelemetryHub::shared().power_snapshot()
}

/// The current session's phone communications status, or an empty snapshot once it ends.
pub fn comms_status_snapshot() -> CommsStatusSnapshot {
    TelemetryHub::shared().comms_snapshot()
}

/// The current session's latest car-to-phone NMEA fix, or `None` until one arrives or after it ends.
///
/// Fed only by [`catplay_carplay_rx_gadget::CarPlayServerSessionEventRx::FeedGpsNmea`]. No live
/// car-side NMEA producer is connected yet (issue #1189), so this is `None` on production tunnels.
pub fn location_snapshot() -> Option<LocationFix> {
    TelemetryHub::shared().location_snapshot()
}

/// The current session's route guidance state, or an empty snapshot once it ends.
pub fn route_guidance_snapshot() -> RouteGuidanceSnapshot {
    TelemetryHub::shared().route_snapshot()
}

/// Points readers at the newest clock producer.
#[derive(Clone, Default)]
pub(crate) struct DeviceTimeHub {
    current: Arc<Mutex<Option<DeviceTimeReader>>>,
}

impl DeviceTimeHub {
    fn shared() -> Self {
        static SHARED: LazyLock<DeviceTimeHub> = LazyLock::new(DeviceTimeHub::default);
        SHARED.clone()
    }

    fn attach(&self, reader: DeviceTimeReader) {
        *self.current.lock().unwrap_or_else(PoisonError::into_inner) = Some(reader);
    }

    fn snapshot(&self) -> Option<DeviceTimeSnapshot> {
        let current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        current.as_ref().and_then(DeviceTimeReader::snapshot)
    }
}

/// The in-app clock of one session, plus the system clock writer when opted in.
struct ClockSink {
    store: DeviceTimeStore,
    os: Option<Arc<dyn OsClock>>,
}

struct TelemetryStores {
    power: PowerStatusStore,
    comms: CommsStatusStore,
    location: NmeaStore,
    route: RouteGuidanceStore,
}

impl TelemetryStores {
    fn new() -> Self {
        Self {
            power: PowerStatusStore::new(),
            comms: CommsStatusStore::new(),
            location: NmeaStore::new(),
            route: RouteGuidanceStore::new(),
        }
    }
}

#[derive(Default)]
struct TelemetryReaders {
    power: Option<PowerStatusReader>,
    comms: Option<CommsStatusReader>,
    location: Option<NmeaReader>,
    route: Option<RouteGuidanceReader>,
}

/// Points readers at the newest telemetry producer. Empty until one exists.
#[derive(Clone, Default)]
pub(crate) struct TelemetryHub {
    readers: Arc<Mutex<TelemetryReaders>>,
}

impl TelemetryHub {
    fn shared() -> Self {
        static SHARED: LazyLock<TelemetryHub> = LazyLock::new(TelemetryHub::default);
        SHARED.clone()
    }

    fn attach(&self, stores: &TelemetryStores) {
        let mut readers = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
        *readers = TelemetryReaders {
            power: Some(stores.power.reader()),
            comms: Some(stores.comms.reader()),
            location: Some(stores.location.reader()),
            route: Some(stores.route.reader()),
        };
    }

    fn power_snapshot(&self) -> PowerStatusSnapshot {
        let readers = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
        readers
            .power
            .as_ref()
            .map(PowerStatusReader::snapshot)
            .unwrap_or_default()
    }

    fn comms_snapshot(&self) -> CommsStatusSnapshot {
        let readers = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
        readers
            .comms
            .as_ref()
            .map(CommsStatusReader::snapshot)
            .unwrap_or_default()
    }

    fn location_snapshot(&self) -> Option<LocationFix> {
        let readers = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
        readers.location.as_ref().and_then(NmeaReader::latest)
    }

    fn route_snapshot(&self) -> RouteGuidanceSnapshot {
        let readers = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
        readers
            .route
            .as_ref()
            .map(RouteGuidanceReader::snapshot)
            .unwrap_or_default()
    }
}

/// Points readers at the newest producer. Empty until one exists.
#[derive(Clone, Default)]
pub(crate) struct NowPlayingHub {
    current: Arc<Mutex<Option<NowPlayingReader>>>,
}

impl NowPlayingHub {
    pub(crate) fn shared() -> Self {
        static SHARED: LazyLock<NowPlayingHub> = LazyLock::new(NowPlayingHub::default);
        SHARED.clone()
    }

    pub(crate) fn attach(&self, reader: NowPlayingReader) {
        *self.current.lock().unwrap_or_else(PoisonError::into_inner) = Some(reader);
    }

    pub(crate) fn snapshot(&self) -> NowPlayingSnapshot {
        let current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        current
            .as_ref()
            .map(NowPlayingReader::snapshot)
            .unwrap_or_default()
    }
}

#[derive(Clone)]
pub(crate) struct NowPlayingSource {
    mfi: MfiDeficeRef,
    name: String,
    hub: NowPlayingHub,
    metadata: bool,
    telemetry: bool,
}

impl NowPlayingSource {
    pub(crate) fn new(mfi: MfiDeficeRef, name: String, hub: NowPlayingHub) -> Self {
        Self {
            mfi,
            name,
            hub,
            metadata: true,
            telemetry: false,
        }
    }

    /// Whether to subscribe to Now Playing; `false` when the session exists only for the clock.
    pub(crate) fn with_metadata(mut self, metadata: bool) -> Self {
        self.metadata = metadata;
        self
    }

    /// Whether to subscribe to the opt-in power, communications, location and route telemetry.
    pub(crate) fn with_telemetry(mut self, telemetry: bool) -> Self {
        self.telemetry = telemetry;
        self
    }

    /// Creates the iAP2 session for one phone incarnation and starts consuming its events.
    pub(crate) fn open(&self) -> CsmSessionBox {
        let identity = CarPlaySessionIdentity {
            display_name: self.name.clone(),
            wants_now_playing: self.metadata,
            wants_call_state: self.metadata,
            wants_telemetry: self.telemetry,
            wants_device_time: true,
            over_wireless_carplay: true,
            ..CarPlaySessionIdentity::default()
        };
        // `nmea_commands` is the car->phone FeedGpsNmea path; it currently has no production
        // car-side producer (issue #1189), so the location store stays empty unless one feeds it.
        let (session, _nmea_commands, events) = CarPlayServerSession::new(Some(self.mfi.clone()), identity);
        let store = NowPlayingStore::new();
        if self.metadata {
            self.hub.attach(store.reader());
        }
        let clock = ClockSink {
            store: DeviceTimeStore::new(),
            os: os_clock::from_env(),
        };
        DeviceTimeHub::shared().attach(clock.store.reader());
        let telemetry = TelemetryStores::new();
        if self.telemetry {
            TelemetryHub::shared().attach(&telemetry);
        }
        spawn(feed(
            events,
            store,
            clock,
            CallStateStore::new(),
            CallEndSignal::shared(),
            telemetry,
        ))
        .detach();
        Box::new(session)
    }
}

/// Runs until the iAP2 session is dropped. Dropping the stores then clears their data.
async fn feed(
    mut events: mpsc::UnboundedReceiver<CarPlayServerSessionEventTx>,
    store: NowPlayingStore,
    clock: ClockSink,
    calls: CallStateStore,
    call_end: CallEndSignal,
    telemetry: TelemetryStores,
) {
    // The phone is silent while paused; an open channel means its session is still up.
    let mut confirm = tokio::time::interval(CONFIRM_PERIOD);
    loop {
        tokio::select! {
            event = events.next() => match event {
                Some(CarPlayServerSessionEventTx::NowPlayingDelta(update)) => store.apply(&update),
                Some(CarPlayServerSessionEventTx::DeviceTimeUpdate(update)) => sync_clock(&clock, &update),
                Some(CarPlayServerSessionEventTx::CallStateUpdate(update)) => {
                    if calls.apply(&update).is_some() {
                        call_end.notify();
                    }
                }
                Some(CarPlayServerSessionEventTx::PowerUpdate(update)) => telemetry.power.apply(&update),
                Some(CarPlayServerSessionEventTx::CommunicationsUpdate(update)) => telemetry.comms.apply(&update),
                Some(CarPlayServerSessionEventTx::LocationInformation(update)) => {
                    apply_location(&telemetry.location, &update);
                }
                Some(CarPlayServerSessionEventTx::RouteGuidanceUpdate(update)) => telemetry.route.apply(&update),
                Some(CarPlayServerSessionEventTx::RouteGuidanceManeuverInformation(update)) => {
                    telemetry.route.apply_maneuver(&update);
                }
                Some(_) => {}
                None => break,
            },
            _ = confirm.tick() => store.confirm_alive(),
        }
    }
}

fn apply_location(store: &NmeaStore, update: &LocationInformation) {
    for sentence in &update.nmea_sentence {
        let sentence: &str = sentence.as_ref();
        if sentence_reports_no_fix(sentence) {
            store.clear();
        } else {
            store.apply_sentence(sentence);
        }
    }
}

fn sync_clock(clock: &ClockSink, update: &DeviceTimeUpdate) {
    let Some(time) = clock.store.apply(update) else {
        log::warn!("Ignoring DeviceTimeUpdate with an implausible timestamp");
        return;
    };
    if let Some(os) = &clock.os
        && let Err(err) = os.set_utc(time.utc)
    {
        log::warn!("Failed to set the system clock from the phone: {err}");
    }
}

#[cfg(test)]
mod tests {
    use std::{
        ffi::OsStr,
        time::{SystemTime, UNIX_EPOCH},
    };

    use catplay_carplay::now_playing::PlaybackState;
    use catplay_csm::msg::{NowPlayingUpdate, NowPlayingUpdateMediaItemAttributes, NowPlayingUpdatePlaybackAttributes, PlaybackStatus};

    use super::*;

    fn no_clock() -> ClockSink {
        ClockSink {
            store: DeviceTimeStore::new(),
            os: None,
        }
    }

    fn no_telemetry() -> TelemetryStores {
        TelemetryStores::new()
    }

    #[derive(Default)]
    struct FakeOsClock(Mutex<Vec<SystemTime>>);

    impl OsClock for FakeOsClock {
        fn set_utc(&self, utc: SystemTime) -> std::io::Result<()> {
            self.0.lock().unwrap().push(utc);
            Err(std::io::ErrorKind::PermissionDenied.into())
        }
    }

    fn update(title: &str) -> CarPlayServerSessionEventTx {
        CarPlayServerSessionEventTx::NowPlayingDelta(NowPlayingUpdate {
            media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
                media_item_title: Some(title.into()),
                ..Default::default()
            }),
            playback_attributes: Some(NowPlayingUpdatePlaybackAttributes {
                playback_status: Some(PlaybackStatus::Playing),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn applies_updates_and_clears_when_the_session_ends() {
        let hub = NowPlayingHub::default();
        assert_eq!(hub.snapshot(), NowPlayingSnapshot::default());

        let (events, receiver) = mpsc::unbounded();
        let store = NowPlayingStore::new();
        hub.attach(store.reader());
        let task = tokio::spawn(feed(
            receiver,
            store,
            no_clock(),
            CallStateStore::new(),
            CallEndSignal::default(),
            no_telemetry(),
        ));
        assert_eq!(hub.snapshot(), NowPlayingSnapshot::default(), "nothing is invented");

        events.unbounded_send(update("synthetic title")).unwrap();
        tokio::task::yield_now().await;
        assert_eq!(hub.snapshot().title(), Some("synthetic title"));
        assert_eq!(hub.snapshot().playback_state(), PlaybackState::Playing);

        drop(events);
        task.await.unwrap();
        assert_eq!(hub.snapshot(), NowPlayingSnapshot::default());
    }

    #[tokio::test]
    async fn late_end_of_an_old_session_keeps_the_newer_metadata() {
        let hub = NowPlayingHub::default();
        let open = || {
            let (events, receiver) = mpsc::unbounded();
            let store = NowPlayingStore::new();
            hub.attach(store.reader());
            (
                events,
                tokio::spawn(feed(
                    receiver,
                    store,
                    no_clock(),
                    CallStateStore::new(),
                    CallEndSignal::default(),
                    no_telemetry(),
                )),
            )
        };
        let (old_events, old_task) = open();
        let (new_events, _new_task) = open();
        new_events.unbounded_send(update("newer")).unwrap();
        tokio::task::yield_now().await;

        drop(old_events);
        old_task.await.unwrap();
        assert_eq!(hub.snapshot().title(), Some("newer"));
    }

    #[tokio::test]
    async fn clock_follows_the_session_and_writes_the_os_clock_only_when_opted_in() {
        const T: u64 = 1_767_225_600;
        for (flag, opted_in) in [(None, false), (Some("0"), false), (Some("true"), false), (Some("1"), true)] {
            let os = Arc::new(FakeOsClock::default());
            let clock = ClockSink {
                store: DeviceTimeStore::new(),
                os: os_clock::opted_in(flag.map(OsStr::new), os.clone()),
            };
            let hub = DeviceTimeHub::default();
            hub.attach(clock.store.reader());
            let (events, receiver) = mpsc::unbounded();
            let task = tokio::spawn(feed(
                receiver,
                NowPlayingStore::new(),
                clock,
                CallStateStore::new(),
                CallEndSignal::default(),
                no_telemetry(),
            ));
            for seconds in [0, T] {
                let update = DeviceTimeUpdate {
                    seconds_since_reference_date: seconds,
                    time_zone_offset_minutes: 60,
                    daylight_savings_offset_minutes: 0,
                };
                events
                    .unbounded_send(CarPlayServerSessionEventTx::DeviceTimeUpdate(update))
                    .unwrap();
            }
            tokio::task::yield_now().await;
            assert!(hub.snapshot().unwrap().utc >= UNIX_EPOCH + Duration::from_secs(T));

            drop(events);
            task.await.unwrap();
            assert_eq!(hub.snapshot(), None, "disconnect clears the clock");
            // A failed write is tolerated; the implausible update never reaches the system clock.
            let written = os.0.lock().unwrap();
            assert_eq!(written.len(), usize::from(opted_in), "flag {flag:?}");
        }
    }

    fn nmea(body: &str) -> String {
        let checksum = body.bytes().fold(0u8, |acc, b| acc ^ b);
        format!("${body}*{checksum:02X}")
    }

    fn valid_gga() -> String {
        nmea("GPGGA,123519,4807.038,N,01131.000,E,1,08,0.9,545.4,M,46.9,M,,")
    }

    fn no_fix_gga() -> String {
        nmea("GPGGA,123519,4807.038,N,01131.000,E,0,08,0.9,545.4,M,46.9,M,,")
    }

    fn void_rmc() -> String {
        nmea("GPRMC,123519,V,4807.038,N,01131.000,E,022.4,084.4,020126,003.1,W")
    }

    fn telemetry_events() -> Vec<CarPlayServerSessionEventTx> {
        use catplay_csm::decoder::CsmPacked;
        use catplay_csm::msg::{BatteryChargingState, CommunicationsUpdateSignalStrength, RouteGuidanceState};

        vec![
            CarPlayServerSessionEventTx::PowerUpdate(PowerUpdate {
                battery_charge_level: Some(77),
                battery_charging_state: Some(BatteryChargingState::Charging),
                ..Default::default()
            }),
            CarPlayServerSessionEventTx::CommunicationsUpdate(CommunicationsUpdate {
                signal_strength: Some(CommunicationsUpdateSignalStrength::Value3Bars),
                airplane_mode_status: Some(true),
                carrier_name: Some("Synthetic Carrier".into()),
                ..Default::default()
            }),
            CarPlayServerSessionEventTx::LocationInformation(LocationInformation {
                nmea_sentence: vec![valid_gga().into()],
            }),
            CarPlayServerSessionEventTx::RouteGuidanceUpdate(RouteGuidanceUpdate {
                route_guidance_state: Some(RouteGuidanceState::RouteSetARouteIsSet),
                current_road_name: Some("Synthetic Road".into()),
                destination_name: Some("Synthetic Destination".into()),
                route_guidance_maneuver_current_list: Some(CsmPacked::from(vec![1u16])),
                ..Default::default()
            }),
            CarPlayServerSessionEventTx::RouteGuidanceManeuverInformation(RouteGuidanceManeuverInformation {
                index: 1,
                maneuver_description: Some("Turn left".into()),
                ..Default::default()
            }),
        ]
    }

    #[tokio::test]
    async fn telemetry_events_reach_each_store_and_clear_on_session_end() {
        let hub = TelemetryHub::default();
        let (events, receiver) = mpsc::unbounded();
        let stores = TelemetryStores::new();
        hub.attach(&stores);
        let task = tokio::spawn(feed(
            receiver,
            NowPlayingStore::new(),
            no_clock(),
            CallStateStore::new(),
            CallEndSignal::default(),
            stores,
        ));
        assert!(hub.power_snapshot().is_empty());
        assert!(hub.comms_snapshot().is_empty());
        assert_eq!(hub.location_snapshot(), None);
        assert!(hub.route_snapshot().is_empty());

        for event in telemetry_events() {
            events.unbounded_send(event).unwrap();
        }
        tokio::task::yield_now().await;

        let power = hub.power_snapshot();
        assert_eq!(power.battery_percent(), Some(77));
        assert_eq!(
            power.charging_state(),
            Some(catplay_carplay::power_status::ChargingState::Charging)
        );
        let comms = hub.comms_snapshot();
        assert_eq!(comms.signal_strength(), Some(3));
        assert_eq!(comms.airplane_mode(), Some(true));
        assert_eq!(comms.carrier_name(), Some("Synthetic Carrier"));
        let location = hub.location_snapshot().expect("location fix");
        assert_eq!(location.fix_quality, Some(1));
        assert!((location.lat_deg.unwrap() - 48.117_3).abs() < 1e-6);
        let route = hub.route_snapshot();
        assert!(!route.is_empty());
        assert_eq!(
            route.route_guidance_state(),
            Some(catplay_csm::msg::RouteGuidanceState::RouteSetARouteIsSet)
        );
        assert_eq!(route.current_road_name(), Some("Synthetic Road"));
        assert_eq!(route.destination_name(), Some("Synthetic Destination"));
        assert_eq!(route.current_maneuver().unwrap().index(), 1);
        assert_eq!(route.current_maneuver().unwrap().maneuver_description(), Some("Turn left"));

        // A valid no-fix GGA and a void RMC both discard the stale position.
        for stale in [no_fix_gga(), void_rmc()] {
            events
                .unbounded_send(CarPlayServerSessionEventTx::LocationInformation(LocationInformation {
                    nmea_sentence: vec![stale.into()],
                }))
                .unwrap();
        }
        tokio::task::yield_now().await;
        assert_eq!(hub.location_snapshot(), None);
        events
            .unbounded_send(CarPlayServerSessionEventTx::LocationInformation(LocationInformation {
                nmea_sentence: vec![valid_gga().into(), no_fix_gga().into()],
            }))
            .unwrap();
        tokio::task::yield_now().await;
        assert_eq!(hub.location_snapshot(), None, "a later void sentence clears the fix");

        drop(events);
        task.await.unwrap();
        assert!(hub.power_snapshot().is_empty());
        assert!(hub.comms_snapshot().is_empty());
        assert_eq!(hub.location_snapshot(), None);
        assert!(hub.route_snapshot().is_empty());
    }

    struct NoopHandle;

    impl catplay_iap2_client::CsmClientHandle for NoopHandle {
        fn disconnect(&self) {}
        fn is_server(&self) -> bool {
            false
        }
        fn is_closed(&self) -> bool {
            false
        }
        fn is_downgrade(&self) -> bool {
            false
        }
        fn is_writable(&self) -> bool {
            true
        }
        fn remote(&self) -> &catplay_iap2_client::CsmRemote {
            unimplemented!("not used by FeedGpsNmea tests")
        }
        fn status(&self) -> catplay_iap2_client::CsmSessionStatus {
            unimplemented!("not used by FeedGpsNmea tests")
        }
        fn send(&self, _packet: &dyn catplay_csm::decoder::AsCsmPacket) -> catplay_iap2_client::CsmSessionResult<()> {
            Ok(())
        }
        fn send_all(&self, _packets: &[catplay_csm::decoder::CsmPacketBox]) -> catplay_iap2_client::CsmSessionResult<()> {
            Ok(())
        }
        fn send_file_reserve(&self) -> Option<u8> {
            None
        }
        fn send_file(&self, _file_id: u8, _file_type: u16, _setup_data: &[u8], _source: Vec<u8>) {}
    }

    #[tokio::test]
    async fn car_to_phone_nmea_command_reaches_location_store() {
        use catplay_carplay_rx_gadget::CarPlayServerSessionEventRx;

        let hub = TelemetryHub::default();
        let (mut session, _commands, events) = CarPlayServerSession::new(
            None,
            CarPlaySessionIdentity {
                has_gps: true,
                wants_telemetry: true,
                ..Default::default()
            },
        );
        let stores = TelemetryStores::new();
        hub.attach(&stores);
        let task = tokio::spawn(feed(
            events,
            NowPlayingStore::new(),
            no_clock(),
            CallStateStore::new(),
            CallEndSignal::default(),
            stores,
        ));
        let handle: catplay_iap2_client::CsmClientHandleRef = Arc::new(NoopHandle);

        session.on_event(
            CarPlayServerSessionEventRx::FeedGpsNmea(LocationInformation {
                nmea_sentence: vec![valid_gga().into()],
            }),
            handle.clone(),
        );
        tokio::task::yield_now().await;
        assert_eq!(hub.location_snapshot().unwrap().fix_quality, Some(1));

        for stale in [no_fix_gga(), void_rmc()] {
            session.on_event(
                CarPlayServerSessionEventRx::FeedGpsNmea(LocationInformation {
                    nmea_sentence: vec![stale.into()],
                }),
                handle.clone(),
            );
        }
        tokio::task::yield_now().await;
        assert_eq!(hub.location_snapshot(), None);

        drop(session);
        task.await.unwrap();
        assert_eq!(hub.location_snapshot(), None);
    }

    #[tokio::test]
    async fn late_end_of_an_old_session_keeps_newer_telemetry() {
        let hub = TelemetryHub::default();
        let open = || {
            let (events, receiver) = mpsc::unbounded();
            let stores = TelemetryStores::new();
            hub.attach(&stores);
            (
                events,
                tokio::spawn(feed(
                    receiver,
                    NowPlayingStore::new(),
                    no_clock(),
                    CallStateStore::new(),
                    CallEndSignal::default(),
                    stores,
                )),
            )
        };
        let (old_events, old_task) = open();
        let (new_events, _new_task) = open();
        for event in telemetry_events() {
            new_events.unbounded_send(event).unwrap();
        }
        tokio::task::yield_now().await;
        assert_eq!(hub.power_snapshot().battery_percent(), Some(77));
        assert_eq!(hub.comms_snapshot().carrier_name(), Some("Synthetic Carrier"));
        assert!(hub.location_snapshot().is_some());
        assert_eq!(hub.route_snapshot().destination_name(), Some("Synthetic Destination"));

        drop(old_events);
        old_task.await.unwrap();
        assert_eq!(hub.power_snapshot().battery_percent(), Some(77));
        assert_eq!(hub.comms_snapshot().carrier_name(), Some("Synthetic Carrier"));
        assert!(hub.location_snapshot().is_some());
        assert_eq!(hub.route_snapshot().destination_name(), Some("Synthetic Destination"));
    }

    #[tokio::test]
    async fn signals_the_end_of_a_call_but_not_a_lost_session() {
        use catplay_csm::msg::{CallStateUpdate, CallStateUpdateStatus};

        let call = |status| CarPlayServerSessionEventTx::CallStateUpdate(CallStateUpdate { status, ..Default::default() });
        let signal = CallEndSignal::default();
        let open = || {
            let (events, receiver) = mpsc::unbounded();
            let task = tokio::spawn(feed(
                receiver,
                NowPlayingStore::new(),
                no_clock(),
                CallStateStore::new(),
                signal.clone(),
                no_telemetry(),
            ));
            (events, task)
        };
        let (events, task) = open();
        events.unbounded_send(call(CallStateUpdateStatus::Active)).unwrap();
        events.unbounded_send(call(CallStateUpdateStatus::Disconnected)).unwrap();
        drop(events);
        task.await.unwrap();
        assert_eq!(signal.latest().0, 1);

        let (events, task) = open();
        events.unbounded_send(call(CallStateUpdateStatus::Active)).unwrap();
        drop(events);
        task.await.unwrap();
        assert_eq!(signal.latest().0, 1);
    }
}
