//! Producer for [`crate::now_playing`]: an iAP2 session tunnelled over wireless CarPlay.
//!
//! Off unless `CATPLAY_NOW_PLAYING=1`, because it adds a session towards the iPhone that has not been
//! qualified on hardware. Each iAP2 session owns its own store, so a late end of an old session cannot
//! clear a newer one's metadata. Nothing here logs metadata.

use std::{
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::Duration,
};

use catplay_carplay::now_playing::{NowPlayingReader, NowPlayingSnapshot, NowPlayingStore, STALE_AFTER};
use catplay_carplay_rx_gadget::{CarPlayServerSession, CarPlayServerSessionEventTx, CarPlaySessionIdentity};
use catplay_iap2_client::CsmSessionBox;
use catplay_mfi::MfiDeficeRef;
use catplay_util::{mpsc, spawn};
use futures::StreamExt;

const CONFIRM_PERIOD: Duration = Duration::from_secs(STALE_AFTER.as_secs() / 3);

pub(crate) fn enabled() -> bool {
    std::env::var_os("CATPLAY_NOW_PLAYING").is_some_and(|value| value == "1")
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
}

impl NowPlayingSource {
    pub(crate) fn new(mfi: MfiDeficeRef, name: String, hub: NowPlayingHub) -> Self {
        Self { mfi, name, hub }
    }

    /// Creates the iAP2 session for one phone incarnation and starts consuming its events.
    pub(crate) fn open(&self) -> CsmSessionBox {
        let identity = CarPlaySessionIdentity {
            display_name: self.name.clone(),
            wants_now_playing: true,
            over_wireless_carplay: true,
            ..CarPlaySessionIdentity::default()
        };
        let (session, _, events) = CarPlayServerSession::new(Some(self.mfi.clone()), identity);
        let store = NowPlayingStore::new();
        self.hub.attach(store.reader());
        spawn(feed(events, store)).detach();
        Box::new(session)
    }
}

/// Runs until the iAP2 session is dropped. Dropping `store` then clears the metadata.
async fn feed(mut events: mpsc::UnboundedReceiver<CarPlayServerSessionEventTx>, store: NowPlayingStore) {
    // The phone is silent while paused; an open channel means its session is still up.
    let mut confirm = tokio::time::interval(CONFIRM_PERIOD);
    loop {
        tokio::select! {
            event = events.next() => match event {
                Some(CarPlayServerSessionEventTx::NowPlayingDelta(update)) => store.apply(&update),
                Some(_) => {}
                None => break,
            },
            _ = confirm.tick() => store.confirm_alive(),
        }
    }
}

#[cfg(test)]
mod tests {
    use catplay_carplay::now_playing::PlaybackState;
    use catplay_csm::msg::{NowPlayingUpdate, NowPlayingUpdateMediaItemAttributes, NowPlayingUpdatePlaybackAttributes, PlaybackStatus};

    use super::*;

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
        let task = tokio::spawn(feed(receiver, store));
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
            (events, tokio::spawn(feed(receiver, store)))
        };
        let (old_events, old_task) = open();
        let (new_events, _new_task) = open();
        new_events.unbounded_send(update("newer")).unwrap();
        tokio::task::yield_now().await;

        drop(old_events);
        old_task.await.unwrap();
        assert_eq!(hub.snapshot().title(), Some("newer"));
    }
}
