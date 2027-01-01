//! Producer for [`crate::now_playing`] and [`crate::device_time`]: one iAP2 session tunnelled over
//! wireless CarPlay.
//!
//! With `CATPLAY_NOW_PLAYING=1` the same session also feeds the passive call state, whose call-end
//! transition ramps resuming music.
//!
//! Off unless `CATPLAY_NOW_PLAYING=1`, `CATPLAY_DEVICE_TIME=1` or `CATPLAY_SYNC_OS_CLOCK=1`, because it
//! adds a session towards the iPhone that has not been qualified on hardware. Each iAP2 session owns its
//! own stores, so a late end of an old session cannot clear a newer one's data. Nothing here logs metadata.

use std::{
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::Duration,
};

use catplay_csm::msg::DeviceTimeUpdate;

use catplay_carplay::call_state::CallStateStore;
use catplay_carplay::device_time::{DeviceTimeReader, DeviceTimeSnapshot, DeviceTimeStore};
use catplay_carplay::now_playing::{NowPlayingReader, NowPlayingSnapshot, NowPlayingStore, STALE_AFTER};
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

/// The paired phone's clock, or `None` until the current session has sent one.
pub fn device_time_snapshot() -> Option<DeviceTimeSnapshot> {
    DeviceTimeHub::shared().snapshot()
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
}

impl NowPlayingSource {
    pub(crate) fn new(mfi: MfiDeficeRef, name: String, hub: NowPlayingHub) -> Self {
        Self {
            mfi,
            name,
            hub,
            metadata: true,
        }
    }

    /// Whether to subscribe to Now Playing; `false` when the session exists only for the clock.
    pub(crate) fn with_metadata(mut self, metadata: bool) -> Self {
        self.metadata = metadata;
        self
    }

    /// Creates the iAP2 session for one phone incarnation and starts consuming its events.
    pub(crate) fn open(&self) -> CsmSessionBox {
        let identity = CarPlaySessionIdentity {
            display_name: self.name.clone(),
            wants_now_playing: self.metadata,
            wants_call_state: self.metadata,
            wants_device_time: true,
            over_wireless_carplay: true,
            ..CarPlaySessionIdentity::default()
        };
        let (session, _, events) = CarPlayServerSession::new(Some(self.mfi.clone()), identity);
        let store = NowPlayingStore::new();
        if self.metadata {
            self.hub.attach(store.reader());
        }
        let clock = ClockSink {
            store: DeviceTimeStore::new(),
            os: os_clock::from_env(),
        };
        DeviceTimeHub::shared().attach(clock.store.reader());
        spawn(feed(events, store, clock, CallStateStore::new(), CallEndSignal::shared())).detach();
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
                Some(_) => {}
                None => break,
            },
            _ = confirm.tick() => store.confirm_alive(),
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
        let task = tokio::spawn(feed(receiver, store, no_clock(), CallStateStore::new(), CallEndSignal::default()));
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
            (events, tokio::spawn(feed(receiver, store, no_clock(), CallStateStore::new(), CallEndSignal::default())))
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
            let task = tokio::spawn(feed(receiver, NowPlayingStore::new(), clock, CallStateStore::new(), CallEndSignal::default()));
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

    #[tokio::test]
    async fn signals_the_end_of_a_call_but_not_a_lost_session() {
        use catplay_csm::msg::{CallStateUpdate, CallStateUpdateStatus};

        let call = |status| CarPlayServerSessionEventTx::CallStateUpdate(CallStateUpdate { status, ..Default::default() });
        let signal = CallEndSignal::default();
        let open = || {
            let (events, receiver) = mpsc::unbounded();
            let task = tokio::spawn(feed(receiver, NowPlayingStore::new(), no_clock(), CallStateStore::new(), signal.clone()));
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
