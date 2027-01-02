//! Producer for [`crate::now_playing`], [`crate::device_time`] and the passive telemetry stores:
//! one iAP2 session tunnelled over wireless CarPlay.
//!
//! With `CATPLAY_NOW_PLAYING=1` the same session also feeds the passive call state, whose call-end
//! transition ramps resuming music. With `CATPLAY_TELEMETRY=1` the session additionally feeds the
//! power, communications, NMEA location and route guidance stores.
//!
//! Location is car-to-phone NMEA: it arrives from the car-facing iAP2 session over
//! [`CarLocationHub`], never from phone iAP2 packets, and is fed into the passive [`NmeaStore`].
//!
//! Off unless `CATPLAY_NOW_PLAYING=1`, `CATPLAY_DEVICE_TIME=1`, `CATPLAY_SYNC_OS_CLOCK=1` or
//! `CATPLAY_TELEMETRY=1`, because it adds a session towards the iPhone that has not been qualified on
//! hardware. Each iAP2 session owns its own stores, so a late end of an old session cannot clear a
//! newer one's data. Nothing here logs metadata, carrier text, location or destination text.

use std::{
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::{Duration, UNIX_EPOCH},
};

use catplay_csm::msg::{
    CommunicationsUpdate, DeviceTimeUpdate, LocationInformation, NowPlayingUpdate, PowerUpdate,
    RouteGuidanceManeuverInformation, RouteGuidanceUpdate,
};

use catplay_carplay::album_art::{AlbumArtReader, AlbumArtSnapshot, AlbumArtStore};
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

/// The current session's bounded album artwork, or `None` while
/// `CATPLAY_NOW_PLAYING=1` is off, no artwork has arrived, or the session ended.
/// Raw artwork bytes are never logged or persisted.
pub fn album_art_snapshot() -> Option<AlbumArtSnapshot> {
    AlbumArtHub::shared().snapshot()
}

/// Build the native widget card context from the live in-memory stores.
///
/// Album artwork is read directly from the current session's
/// [`AlbumArtHub`]/`AlbumArtStore` snapshot via [`WidgetCardContext::with_album_art`];
/// raw bytes and track metadata are never logged or persisted.
pub fn live_widget_card_context() -> crate::widget_cards::WidgetCardContext {
    use crate::widget_cards::WidgetCardContext;

    let mut context = WidgetCardContext::new()
        .with_now_playing(now_playing_snapshot())
        .with_route(route_guidance_snapshot())
        .with_power(power_status_snapshot())
        .with_comms(comms_status_snapshot());
    if let Some(device_time) = device_time_snapshot() {
        context = context.with_device_time(device_time);
    }
    if let Some(album_art) = AlbumArtHub::shared().snapshot() {
        context = context.with_album_art(album_art);
    }
    context
}

/// Lightweight change fingerprint of the live widget inputs.
///
/// Covers now-playing metadata/status/progress bucket, album-art generation,
/// transfer id and byte length, the clock minute, power fields and route/comms
/// updates. It performs no heap allocations and never hashes raw artwork bytes,
/// so the render loop can poll it cheaply for dirty checks.
pub fn live_widget_fingerprint() -> u64 {
    let mut fp = LiveFingerprint::new();
    fp.mix(NowPlayingHub::shared().fingerprint());
    fp.mix(AlbumArtHub::shared().fingerprint());
    fp.mix(DeviceTimeHub::shared().fingerprint());
    fp.mix(TelemetryHub::shared().power_fingerprint());
    fp.mix(TelemetryHub::shared().comms_fingerprint());
    fp.mix(TelemetryHub::shared().route_fingerprint());
    fp.finish()
}

/// Change fingerprint restricted to the widgets currently configured on the
/// split strip.
///
/// A clock-only strip ignores now-playing metadata/progress and album art, so
/// their updates do not invalidate the cached frame or trigger re-encodes. The
/// fingerprint still performs no heap allocations and never hashes raw
/// artwork bytes. `Connection` has no live input in `WidgetCardContext` yet.
pub fn live_widget_fingerprint_for(config: &catplay_fb::split_screen::SplitConfig) -> u64 {
    use catplay_fb::split_screen::WidgetId;

    let (mut clock, mut media, mut network) = (false, false, false);
    for widget in config.widgets.as_slice() {
        match widget {
            WidgetId::Clock => clock = true,
            WidgetId::Audio | WidgetId::Media => media = true,
            WidgetId::Network => network = true,
            WidgetId::Connection => {}
        }
    }
    let mut fp = LiveFingerprint::new();
    if clock {
        fp.mix(DeviceTimeHub::shared().fingerprint());
    }
    if media {
        fp.mix(NowPlayingHub::shared().fingerprint());
        fp.mix(AlbumArtHub::shared().fingerprint());
    }
    if network {
        fp.mix(TelemetryHub::shared().comms_fingerprint());
    }
    fp.finish()
}

const FNV_OFFSET: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;

#[derive(Clone, Copy)]
struct LiveFingerprint(u64);

impl LiveFingerprint {
    const fn new() -> Self {
        Self(FNV_OFFSET)
    }

    fn mix(&mut self, value: u64) {
        for byte in value.to_le_bytes() {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(FNV_PRIME);
        }
    }

    fn finish(self) -> u64 {
        self.0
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
/// Fed by the car-facing iAP2 session's `LocationInformation` producer through [`CarLocationHub`].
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

    fn fingerprint(&self) -> u64 {
        let current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(snapshot) = current.as_ref().and_then(DeviceTimeReader::snapshot) else {
            return 0;
        };
        let local = snapshot.local();
        let seconds = local
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        let mut fp = LiveFingerprint::new();
        fp.mix(1);
        fp.mix(seconds / 60);
        fp.mix((i64::from(snapshot.time_zone_offset_minutes)) as u64);
        fp.mix((i64::from(snapshot.daylight_savings_offset_minutes)) as u64);
        fp.finish()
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

    fn power_fingerprint(&self) -> u64 {
        let readers = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
        readers
            .power
            .as_ref()
            .map_or_else(|| PowerStatusSnapshot::default().fingerprint(), PowerStatusReader::fingerprint)
    }

    fn comms_fingerprint(&self) -> u64 {
        let readers = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
        readers
            .comms
            .as_ref()
            .map_or_else(|| CommsStatusSnapshot::default().fingerprint(), CommsStatusReader::fingerprint)
    }

    fn route_fingerprint(&self) -> u64 {
        let readers = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
        readers
            .route
            .as_ref()
            .map_or_else(|| RouteGuidanceSnapshot::default().fingerprint(), RouteGuidanceReader::fingerprint)
    }
}

/// Forwards validated car-side NMEA messages from the car-facing iAP2 session to the
/// active wireless telemetry session's store.
#[derive(Clone, Default)]
pub(crate) struct CarLocationHub {
    sender: Arc<Mutex<Option<mpsc::UnboundedSender<LocationInformation>>>>,
}

impl CarLocationHub {
    fn shared() -> Self {
        static SHARED: LazyLock<CarLocationHub> = LazyLock::new(CarLocationHub::default);
        SHARED.clone()
    }

    fn attach(&self, sender: mpsc::UnboundedSender<LocationInformation>) {
        *self.sender.lock().unwrap_or_else(PoisonError::into_inner) = Some(sender);
    }

    fn forward(&self, update: LocationInformation) {
        let sender = self.sender.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some(sender) = sender {
            let _ = sender.unbounded_send(update);
        }
    }
}

pub(crate) fn car_location_sink() -> catplay_carplay_tx_gadget::carplay_client_session::LocationSink {
    Arc::new(|update| CarLocationHub::shared().forward(update))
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

    fn fingerprint(&self) -> u64 {
        let current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        current
            .as_ref()
            .map_or_else(|| NowPlayingSnapshot::default().fingerprint(), NowPlayingReader::fingerprint)
    }
}

/// Points readers at the newest session's album artwork store. Empty until one exists.
#[derive(Clone, Default)]
pub(crate) struct AlbumArtHub {
    current: Arc<Mutex<Option<AlbumArtReader>>>,
}

impl AlbumArtHub {
    pub(crate) fn shared() -> Self {
        static SHARED: LazyLock<AlbumArtHub> = LazyLock::new(AlbumArtHub::default);
        SHARED.clone()
    }

    pub(crate) fn attach(&self, reader: AlbumArtReader) {
        *self.current.lock().unwrap_or_else(PoisonError::into_inner) = Some(reader);
    }

    pub(crate) fn snapshot(&self) -> Option<AlbumArtSnapshot> {
        let current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        current.as_ref().and_then(AlbumArtReader::snapshot)
    }

    fn fingerprint(&self) -> u64 {
        let current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        current.as_ref().map_or(0, AlbumArtReader::fingerprint)
    }
}

#[derive(Default)]
struct TrackIdentity {
    persistent_id: Option<u64>,
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
}

impl TrackIdentity {
    fn is_empty(&self) -> bool {
        self.persistent_id.is_none()
            && self.title.is_none()
            && self.artist.is_none()
            && self.album.is_none()
    }
}

fn update_identity_field<T: Clone + PartialEq>(
    current: &mut Option<T>,
    incoming: Option<&T>,
    changed: &mut bool,
    arrived: &mut bool,
) {
    let Some(value) = incoming else {
        return;
    };
    *arrived = true;
    match current {
        Some(existing) if existing != value => {
            *changed = true;
            *existing = value.clone();
        }
        Some(_) => {}
        None => *current = Some(value.clone()),
    }
}

/// Per-session ingestion of iAP2 artwork events into the bounded store.
///
/// `NowPlayingUpdate` arrives as partial deltas, so a track generation is only
/// begun when a known track identity field actually changes or the advertised
/// artwork transfer identifier changes. The generation is captured at offer
/// time, not when the file transfer later completes.
struct AlbumArtIngest {
    store: AlbumArtStore,
    track: TrackIdentity,
    artwork_transfer_id: Option<u8>,
    generation: Option<u64>,
}

impl AlbumArtIngest {
    fn new(store: AlbumArtStore) -> Self {
        Self {
            store,
            track: TrackIdentity::default(),
            artwork_transfer_id: None,
            generation: None,
        }
    }

    fn on_now_playing(&mut self, update: &NowPlayingUpdate) {
        let Some(attrs) = update.media_item_attributes.as_ref() else {
            return;
        };
        let had_identity = !self.track.is_empty();
        let mut track_changed = false;
        let mut arrived = false;
        update_identity_field(
            &mut self.track.persistent_id,
            attrs.media_item_persistent_identifier.as_ref(),
            &mut track_changed,
            &mut arrived,
        );
        update_identity_field(
            &mut self.track.title,
            attrs.media_item_title.as_ref(),
            &mut track_changed,
            &mut arrived,
        );
        update_identity_field(
            &mut self.track.artist,
            attrs.media_item_artist.as_ref(),
            &mut track_changed,
            &mut arrived,
        );
        update_identity_field(
            &mut self.track.album,
            attrs.media_item_album_title.as_ref(),
            &mut track_changed,
            &mut arrived,
        );
        if !had_identity && arrived && self.generation.is_none() {
            track_changed = true;
        }

        let mut next_artwork = self.artwork_transfer_id;
        let mut artwork_changed = false;
        if let Some(transfer_id) = attrs.media_item_artwork_file_transfer_identifier {
            if next_artwork != Some(transfer_id) {
                artwork_changed = true;
            }
            next_artwork = Some(transfer_id);
        } else if track_changed {
            if next_artwork.is_some() {
                artwork_changed = true;
            }
            next_artwork = None;
        }

        if track_changed || artwork_changed {
            self.artwork_transfer_id = next_artwork;
            self.generation = Some(self.store.begin_track(next_artwork));
        }
    }

    fn on_cover_art_invalidated(&mut self) {
        self.store.invalidate_artwork();
    }

    fn on_cover_art_failure(&mut self) {
        self.store.clear();
        self.generation = None;
    }

    fn on_cover_art(&mut self, bytes: &[u8]) {
        let (Some(transfer_id), Some(generation)) = (self.artwork_transfer_id, self.generation) else {
            return;
        };
        if let Err(err) = self.store.accept_artwork(transfer_id, generation, bytes) {
            log::debug!("Rejected cover art transfer {transfer_id}: {err:?}");
        }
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
        let (session, _nmea_commands, events) = CarPlayServerSession::new(Some(self.mfi.clone()), identity);
        let store = NowPlayingStore::new();
        let album_art = AlbumArtStore::new();
        if self.metadata {
            self.hub.attach(store.reader());
            AlbumArtHub::shared().attach(album_art.reader());
        }
        let clock = ClockSink {
            store: DeviceTimeStore::new(),
            os: os_clock::from_env(),
        };
        DeviceTimeHub::shared().attach(clock.store.reader());
        let telemetry = TelemetryStores::new();
        let car_location = if self.telemetry {
            TelemetryHub::shared().attach(&telemetry);
            let (sender, receiver) = mpsc::unbounded();
            CarLocationHub::shared().attach(sender);
            Some(receiver)
        } else {
            None
        };
        spawn(feed(
            events,
            store,
            album_art,
            clock,
            CallStateStore::new(),
            CallEndSignal::shared(),
            telemetry,
            car_location,
        ))
        .detach();
        Box::new(session)
    }
}

/// Runs until the iAP2 session is dropped. Dropping the stores then clears their data.
async fn next_car_location(
    receiver: &mut Option<mpsc::UnboundedReceiver<LocationInformation>>,
) -> Option<LocationInformation> {
    match receiver.as_mut() {
        Some(receiver) => receiver.next().await,
        None => None,
    }
}

async fn feed(
    mut events: mpsc::UnboundedReceiver<CarPlayServerSessionEventTx>,
    store: NowPlayingStore,
    album_art: AlbumArtStore,
    clock: ClockSink,
    calls: CallStateStore,
    call_end: CallEndSignal,
    telemetry: TelemetryStores,
    mut car_location: Option<mpsc::UnboundedReceiver<LocationInformation>>,
) {
    let mut album_art = AlbumArtIngest::new(album_art);
    // The phone is silent while paused; an open channel means its session is still up.
    let mut confirm = tokio::time::interval(CONFIRM_PERIOD);
    loop {
        tokio::select! {
            event = events.next() => match event {
                Some(CarPlayServerSessionEventTx::NowPlayingDelta(update)) => {
                    album_art.on_now_playing(&update);
                    store.apply(&update);
                }
                Some(CarPlayServerSessionEventTx::CoverArtInvalidated) => album_art.on_cover_art_invalidated(),
                Some(CarPlayServerSessionEventTx::CoverArtFailure) => album_art.on_cover_art_failure(),
                Some(CarPlayServerSessionEventTx::CoverArt(bytes)) => album_art.on_cover_art(&bytes),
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
            update = next_car_location(&mut car_location), if car_location.is_some() => {
                if let Some(update) = update {
                    apply_location(&telemetry.location, &update);
                } else {
                    car_location = None;
                }
            }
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

    static LIVE_WIDGET_TEST_LOCK: Mutex<()> = Mutex::new(());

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

    fn track_update(title: &str, artwork_id: Option<u8>) -> NowPlayingUpdate {
        NowPlayingUpdate {
            media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
                media_item_title: Some(title.into()),
                media_item_artwork_file_transfer_identifier: artwork_id,
                ..Default::default()
            }),
            playback_attributes: Some(NowPlayingUpdatePlaybackAttributes {
                playback_status: Some(PlaybackStatus::Playing),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn jpeg(secret: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0xff, 0xd8, 0xff, 0xe0];
        bytes.extend_from_slice(secret);
        bytes
    }

    #[test]
    fn partial_now_playing_updates_preserve_existing_artwork() {
        let mut ingest = AlbumArtIngest::new(AlbumArtStore::new());
        ingest.on_now_playing(&track_update("Synthetic A", Some(129)));
        ingest.on_cover_art(&jpeg(b"art-a"));
        let art = ingest.store.reader().snapshot().expect("artwork accepted");
        assert_eq!(art.transfer_id(), 129);

        // Playback-only delta and a repeated media item delta are not track changes.
        ingest.on_now_playing(&NowPlayingUpdate {
            playback_attributes: Some(NowPlayingUpdatePlaybackAttributes {
                playback_status: Some(PlaybackStatus::Paused),
                ..Default::default()
            }),
            ..Default::default()
        });
        ingest.on_now_playing(&NowPlayingUpdate {
            media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
                media_item_title: Some("Synthetic A".into()),
                media_item_artwork_file_transfer_identifier: Some(129),
                ..Default::default()
            }),
            ..Default::default()
        });
        let preserved = ingest.store.reader().snapshot().expect("artwork preserved");
        assert_eq!(preserved.generation(), art.generation());
        assert_eq!(preserved.bytes(), art.bytes());
    }

    #[test]
    fn new_artwork_id_or_track_change_advances_generation_and_rejects_stale_completion() {
        let mut ingest = AlbumArtIngest::new(AlbumArtStore::new());
        ingest.on_now_playing(&track_update("Synthetic A", Some(1)));
        ingest.on_cover_art(&jpeg(b"art-a"));
        let first = ingest.store.reader().snapshot().expect("first art");
        let old_generation = first.generation();

        // Same track, new artwork transfer id.
        ingest.on_now_playing(&track_update("Synthetic A", Some(2)));
        assert!(ingest.store.reader().snapshot().is_none());
        let second_generation = ingest.generation.expect("generation captured at offer");
        assert!(second_generation > old_generation);
        assert_eq!(
            ingest.store.accept_artwork(1, old_generation, &jpeg(b"stale")),
            Err(catplay_carplay::album_art::AlbumArtError::StaleGeneration)
        );
        assert!(ingest.store.reader().snapshot().is_none());
        ingest.on_cover_art(&jpeg(b"art-b"));
        let second = ingest.store.reader().snapshot().expect("second art");
        assert_eq!(second.transfer_id(), 2);
        assert_eq!(second.generation(), second_generation);

        // Track change with the reused artwork id starts another generation.
        ingest.on_now_playing(&track_update("Synthetic B", Some(2)));
        assert!(ingest.store.reader().snapshot().is_none());
        let third_generation = ingest.generation.expect("generation at track change");
        assert!(third_generation > second_generation);
        assert_eq!(
            ingest.store.accept_artwork(2, second_generation, &jpeg(b"stale-b")),
            Err(catplay_carplay::album_art::AlbumArtError::StaleGeneration)
        );
        ingest.on_cover_art(&jpeg(b"art-c"));
        assert_eq!(
            ingest.store.reader().snapshot().expect("third art").generation(),
            third_generation
        );
    }

    #[test]
    fn cover_art_failure_and_invalidation_do_not_leave_stale_artwork() {
        let mut ingest = AlbumArtIngest::new(AlbumArtStore::new());
        ingest.on_now_playing(&track_update("Synthetic A", Some(7)));
        ingest.on_cover_art(&jpeg(b"art"));
        let generation = ingest.generation.expect("generation");
        ingest.on_cover_art_invalidated();
        assert!(ingest.store.reader().snapshot().is_none());
        // Invalidation keeps the offer generation for this transfer.
        ingest.on_cover_art(&jpeg(b"art-2"));
        assert!(ingest.store.reader().snapshot().is_some());

        ingest.on_now_playing(&track_update("Synthetic A", Some(8)));
        ingest.on_cover_art_failure();
        assert!(ingest.store.reader().snapshot().is_none());
        assert_eq!(
            ingest.store.accept_artwork(8, generation, &jpeg(b"late")),
            Err(catplay_carplay::album_art::AlbumArtError::StaleGeneration)
        );
        ingest.on_cover_art(&jpeg(b"late"));
        assert!(ingest.store.reader().snapshot().is_none());
    }

    #[tokio::test]
    async fn album_art_snapshot_clears_when_the_session_ends() {
        let hub = AlbumArtHub::default();
        let (events, receiver) = mpsc::unbounded();
        let store = AlbumArtStore::new();
        hub.attach(store.reader());
        let task = tokio::spawn(feed(
            receiver,
            NowPlayingStore::new(),
            store,
            no_clock(),
            CallStateStore::new(),
            CallEndSignal::default(),
            no_telemetry(),
            None,
        ));
        assert!(hub.snapshot().is_none());

        events
            .unbounded_send(CarPlayServerSessionEventTx::NowPlayingDelta(track_update(
                "Synthetic A",
                Some(129),
            )))
            .unwrap();
        events
            .unbounded_send(CarPlayServerSessionEventTx::CoverArtInvalidated)
            .unwrap();
        events
            .unbounded_send(CarPlayServerSessionEventTx::CoverArt(jpeg(b"art")))
            .unwrap();
        tokio::task::yield_now().await;
        let art = hub.snapshot().expect("artwork reached snapshot");
        assert_eq!(art.transfer_id(), 129);
        assert_eq!(art.mime(), "image/jpeg");

        drop(events);
        task.await.unwrap();
        assert!(hub.snapshot().is_none());
    }

    #[test]
    fn live_widget_card_context_carries_album_art_hub_snapshot() {
        let _guard = LIVE_WIDGET_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let store = AlbumArtStore::new();
        let generation = store.begin_track(Some(7));
        let bytes = crate::widget_album_art::test_support::synthetic_png(16, 16);
        store
            .accept_artwork(7, generation, &bytes)
            .expect("synthetic artwork accepted");
        AlbumArtHub::shared().attach(store.reader());

        let context = live_widget_card_context();
        let art = context
            .album_art
            .as_ref()
            .expect("live hub artwork reaches card context");
        assert_eq!(art.transfer_id(), 7);
        assert_eq!(art.bytes().len(), bytes.len());

        drop(store);
        assert!(live_widget_card_context().album_art.is_none());
    }

    #[test]
    fn live_widget_fingerprint_tracks_artwork_generation_and_now_playing() {
        let _guard = LIVE_WIDGET_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let art = AlbumArtStore::new();
        let now = NowPlayingStore::new();
        AlbumArtHub::shared().attach(art.reader());
        NowPlayingHub::shared().attach(now.reader());

        let base = live_widget_fingerprint();
        now.apply(&track_update("Synthetic A", Some(7)));
        let track = live_widget_fingerprint();
        assert_ne!(track, base, "now-playing metadata change must change the fingerprint");

        let generation = art.begin_track(Some(7));
        let began = live_widget_fingerprint();
        assert_ne!(began, track, "new artwork generation must change the fingerprint");

        let bytes = crate::widget_album_art::test_support::synthetic_png(16, 16);
        art.accept_artwork(7, generation, &bytes)
            .expect("synthetic artwork accepted");
        let artwork = live_widget_fingerprint();
        assert_ne!(artwork, began, "accepted artwork must change the fingerprint");

        now.apply(&track_update("Synthetic B", Some(7)));
        let next_track = live_widget_fingerprint();
        assert_ne!(next_track, artwork, "new track metadata must change the fingerprint");

        let playback = |elapsed| NowPlayingUpdate {
            media_item_attributes: None,
            playback_attributes: Some(NowPlayingUpdatePlaybackAttributes {
                playback_status: Some(PlaybackStatus::Playing),
                playback_elapsed_time_in_milliseconds: Some(elapsed),
                ..Default::default()
            }),
            ..Default::default()
        };
        now.apply(&playback(1_000));
        let first_bucket = live_widget_fingerprint();
        now.apply(&playback(1_800));
        assert_eq!(
            live_widget_fingerprint(),
            first_bucket,
            "progress within the same one-second bucket keeps the same fingerprint"
        );
        now.apply(&playback(2_100));
        assert_ne!(
            live_widget_fingerprint(),
            first_bucket,
            "progress entering a new bucket must change the fingerprint"
        );

        drop(art);
        drop(now);
    }

    #[test]
    fn widget_fingerprint_ignores_playback_progress_for_clock_only_strips() {
        let _guard = LIVE_WIDGET_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let art = AlbumArtStore::new();
        let now = NowPlayingStore::new();
        AlbumArtHub::shared().attach(art.reader());
        NowPlayingHub::shared().attach(now.reader());
        let clock = catplay_fb::split_screen::SplitConfig::parse("side", "clock");
        let media = catplay_fb::split_screen::SplitConfig::parse("side", "media");
        let clock_base = live_widget_fingerprint_for(&clock);
        let media_base = live_widget_fingerprint_for(&media);

        let playback = |elapsed| NowPlayingUpdate {
            media_item_attributes: None,
            playback_attributes: Some(NowPlayingUpdatePlaybackAttributes {
                playback_status: Some(PlaybackStatus::Playing),
                playback_elapsed_time_in_milliseconds: Some(elapsed),
                ..Default::default()
            }),
            ..Default::default()
        };
        now.apply(&playback(1_000));
        assert_eq!(
            live_widget_fingerprint_for(&clock),
            clock_base,
            "playback progress must not dirty a clock-only strip"
        );
        assert_ne!(live_widget_fingerprint_for(&media), media_base);

        let media_before_track = live_widget_fingerprint_for(&media);
        now.apply(&track_update("Synthetic A", Some(7)));
        assert_eq!(
            live_widget_fingerprint_for(&clock),
            clock_base,
            "now-playing metadata must not dirty a clock-only strip"
        );
        assert_ne!(
            live_widget_fingerprint_for(&media),
            media_before_track,
            "now-playing metadata must dirty a media strip"
        );

        drop(art);
        drop(now);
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
            AlbumArtStore::new(),
            no_clock(),
            CallStateStore::new(),
            CallEndSignal::default(),
            no_telemetry(),
            None,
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
                    AlbumArtStore::new(),
                    no_clock(),
                    CallStateStore::new(),
                    CallEndSignal::default(),
                    no_telemetry(),
                    None,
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
                AlbumArtStore::new(),
                clock,
                CallStateStore::new(),
                CallEndSignal::default(),
                no_telemetry(),
                None,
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

    fn valid_rmc() -> String {
        nmea("GPRMC,123519,A,4807.038,N,01131.000,E,022.4,084.4,020126,003.1,W")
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
            AlbumArtStore::new(),
            no_clock(),
            CallStateStore::new(),
            CallEndSignal::default(),
            stores,
            None,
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
            AlbumArtStore::new(),
            no_clock(),
            CallStateStore::new(),
            CallEndSignal::default(),
            stores,
            None,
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
    async fn car_location_bridge_feeds_nmea_store_and_clears_on_no_fix() {
        let hub = TelemetryHub::default();
        let stores = TelemetryStores::new();
        hub.attach(&stores);
        let (events, receiver) = mpsc::unbounded();
        let (car_tx, car_rx) = mpsc::unbounded();
        let car_bridge = CarLocationHub::default();
        car_bridge.attach(car_tx);
        let task = tokio::spawn(feed(
            receiver,
            NowPlayingStore::new(),
            AlbumArtStore::new(),
            no_clock(),
            CallStateStore::new(),
            CallEndSignal::default(),
            stores,
            Some(car_rx),
        ));

        car_bridge.forward(LocationInformation {
            nmea_sentence: vec![valid_gga().into()],
        });
        tokio::task::yield_now().await;
        let fix = hub.location_snapshot().expect("valid GGA reaches NmeaStore");
        assert_eq!(fix.fix_quality, Some(1));
        assert_eq!(fix.satellites, Some(8));
        assert_eq!(fix.utc_date, None);

        car_bridge.forward(LocationInformation {
            nmea_sentence: vec![valid_rmc().into()],
        });
        tokio::task::yield_now().await;
        let fix = hub.location_snapshot().expect("valid RMC merges into NmeaStore");
        assert_eq!(fix.fix_quality, Some(1));
        assert_eq!(fix.utc_date.map(|date| (date.year, date.month, date.day)), Some((2026, 1, 2)));

        car_bridge.forward(LocationInformation {
            nmea_sentence: vec![no_fix_gga().into()],
        });
        tokio::task::yield_now().await;
        assert_eq!(hub.location_snapshot(), None, "GGA quality 0 clears the stale fix");

        car_bridge.forward(LocationInformation {
            nmea_sentence: vec![valid_gga().into()],
        });
        tokio::task::yield_now().await;
        assert!(hub.location_snapshot().is_some());
        car_bridge.forward(LocationInformation {
            nmea_sentence: vec![void_rmc().into()],
        });
        tokio::task::yield_now().await;
        assert_eq!(hub.location_snapshot(), None, "RMC status V clears the stale fix");

        drop(events);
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
                    AlbumArtStore::new(),
                    no_clock(),
                    CallStateStore::new(),
                    CallEndSignal::default(),
                    stores,
                    None,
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
                AlbumArtStore::new(),
                no_clock(),
                CallStateStore::new(),
                signal.clone(),
                no_telemetry(),
                None,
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
