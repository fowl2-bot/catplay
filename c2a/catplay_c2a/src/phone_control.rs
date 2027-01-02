//! Applies the file-based phone commands of [`catplay_carplay::phone_control`]
//! to the running wireless receiver.

use std::{
    io,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use futures::future::BoxFuture;

use macaddr::MacAddr6;

use catplay_carplay::{
    carplay_rx::AirPlayReceiverSink,
    phone_control::{PhoneCommand, PhoneControlError, PhoneControlFiles, PhoneControlStatus},
    phone_priority::PhonePriorityStore,
};
use catplay_carplay_rx_gadget::CarPlayWirelessGadget;
use log::{info, warn};

use crate::phone_picker::{
    ActionKind, MAX_PHONES, Notice, PhoneAction, PhoneBridge, PhoneEntry, PhoneId, PhoneList, SubmitError, sanitize_name,
};

const POLL_INTERVAL: Duration = Duration::from_millis(500);
/// How often the picker's list is rebuilt while the picker is reachable.
const SNAPSHOT_INTERVAL: Duration = Duration::from_secs(2);
/// The list is only kept fresh this long after the car UI last asked for it.
const WANT_WINDOW: Duration = Duration::from_secs(10);
/// A switch that has not connected by then is given up.
const SWITCH_TIMEOUT: Duration = Duration::from_secs(45);
const NOTICE_TTL: Duration = Duration::from_secs(10);
/// One bond listing may take this long. It runs beside the render loop, never in it.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(1);
/// While lookups fail, the last listing is shown this long, then none.
const BONDS_MAX_AGE: Duration = Duration::from_secs(10);

/// Lists the adapter's bonded devices; `Ok(None)` when there is no bond database.
pub(crate) type BondLookup =
    Arc<dyn Fn(String) -> BoxFuture<'static, io::Result<Option<Vec<catplay_bt::PairedDevice>>>> + Send + Sync>;

#[cfg(target_os = "linux")]
fn bluez_lookup() -> BondLookup {
    Arc::new(|adapter: String| Box::pin(async move { catplay_bt::paired_devices(&adapter).await }))
}

#[cfg(not(target_os = "linux"))]
fn bluez_lookup() -> BondLookup {
    Arc::new(|_adapter: String| Box::pin(async { Ok(None) }))
}

enum Found {
    Listed(Vec<Bonded>),
    NoDatabase,
    Failed,
}

/// The newest bond listing. Lookups run as their own task with a timeout, so a
/// slow or hung bond lookup never stalls the caller; the caller only reads the cache.
struct BondCache {
    lookup: BondLookup,
    timeout: Duration,
    task: Option<tokio::task::JoinHandle<Found>>,
    /// The last answer and when it came; inner `None` means no database.
    known: Option<(Instant, Option<Vec<Bonded>>)>,
    next: Instant,
}

impl BondCache {
    fn new(lookup: BondLookup) -> Self {
        Self {
            lookup,
            timeout: LOOKUP_TIMEOUT,
            task: None,
            known: None,
            next: Instant::now(),
        }
    }

    /// Starts a lookup unless one is running or the last one is recent.
    fn refresh(&mut self, adapter: &str) {
        if self.task.is_some() || Instant::now() < self.next {
            return;
        }
        self.next = Instant::now() + SNAPSHOT_INTERVAL;
        let lookup = (self.lookup)(adapter.to_owned());
        let timeout = self.timeout;
        self.task = Some(tokio::spawn(async move {
            match tokio::time::timeout(timeout, lookup).await {
                Ok(Ok(Some(list))) => Found::Listed(
                    list.into_iter()
                        .map(|d| Bonded {
                            addr: d.addr,
                            name: d.name,
                            connected: d.connected,
                        })
                        .collect(),
                ),
                Ok(Ok(None)) => Found::NoDatabase,
                Ok(Err(err)) => {
                    warn!("Listing paired phones failed: {}", err.kind());
                    Found::Failed
                }
                Err(_) => {
                    warn!("Listing paired phones timed out");
                    Found::Failed
                }
            }
        }));
    }

    /// Takes a finished lookup's answer without waiting. True if it arrived.
    async fn collect(&mut self) -> bool {
        if !self.task.as_ref().is_some_and(|task| task.is_finished()) {
            return false;
        }
        let Some(task) = self.task.take() else {
            return false;
        };
        let found = task.await.unwrap_or(Found::Failed);
        let now = Instant::now();
        match found {
            Found::Listed(list) => self.known = Some((now, Some(list))),
            Found::NoDatabase => self.known = Some((now, None)),
            // A recent listing outlives one failed lookup; `current` ages it out.
            Found::Failed if self.known.as_ref().is_some_and(|(_, list)| list.is_some()) => {}
            Found::Failed => self.known = Some((now, None)),
        }
        true
    }

    /// `None` until the first answer. Then the listing, or `Some(None)` when
    /// there is no database or the last good listing is too old.
    fn current(&self) -> Option<Option<&[Bonded]>> {
        let (at, list) = self.known.as_ref()?;
        Some(list.as_deref().filter(|_| at.elapsed() <= BONDS_MAX_AGE))
    }
}

impl Drop for BondCache {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// A switch to one phone, in progress. The receiver holds the selection in
/// memory; the configured priority list is never written for it.
struct SwitchState {
    target: MacAddr6,
    deadline: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SwitchEnd {
    Connected,
    Abandoned,
    Failed,
}

pub(crate) struct PhoneControlRunner {
    files: PhoneControlFiles,
    /// Must be the list the receiver itself uses.
    priority: PhonePriorityStore,
    next_poll: Instant,
    bridge: Arc<PhoneBridge>,
    bt_name: String,
    switch: Option<SwitchState>,
    notice: Option<(Notice, Instant)>,
    next_snapshot: Instant,
    bonds: BondCache,
    /// The confirmed active phone of the last published list. Disconnects and
    /// switches act on this phone only.
    active_peer: Option<MacAddr6>,
    /// Tests stand in for the bond lookup: `Some(list)` is what it reports.
    #[cfg(test)]
    bonded: Option<Option<Vec<catplay_bt::PairedDevice>>>,
    /// Tests stand in for the receiver's projection check.
    #[cfg(test)]
    projecting: Option<bool>,
    /// Tests stand in for the receiver's link: the last linked phone and
    /// whether a session runs.
    #[cfg(test)]
    link: Option<(Option<MacAddr6>, bool)>,
    /// Tests make the Bluetooth disconnect fail.
    #[cfg(test)]
    disconnect_fails: bool,
    /// Tests see which phone each disconnect was aimed at.
    #[cfg(test)]
    disconnected: Vec<Option<MacAddr6>>,
}

/// One bonded phone as the Bluetooth backend reports it. Never printed.
#[derive(Clone)]
struct Bonded {
    addr: MacAddr6,
    name: Option<String>,
    connected: bool,
}

impl PhoneControlRunner {
    pub(crate) fn new(persist_dir: &Path, bridge: Arc<PhoneBridge>, bt_name: &str) -> Self {
        Self::with_store(persist_dir, PhonePriorityStore::default(), bridge, bt_name, bluez_lookup())
    }

    fn with_store(
        persist_dir: &Path,
        priority: PhonePriorityStore,
        bridge: Arc<PhoneBridge>,
        bt_name: &str,
        lookup: BondLookup,
    ) -> Self {
        Self {
            files: PhoneControlFiles::new(persist_dir),
            priority,
            next_poll: Instant::now(),
            bridge,
            bt_name: sanitize_name(bt_name).unwrap_or_default(),
            switch: None,
            notice: None,
            next_snapshot: Instant::now(),
            bonds: BondCache::new(lookup),
            active_peer: None,
            #[cfg(test)]
            bonded: None,
            #[cfg(test)]
            projecting: None,
            #[cfg(test)]
            link: None,
            #[cfg(test)]
            disconnect_fails: false,
            #[cfg(test)]
            disconnected: Vec::new(),
        }
    }

    /// Without a receiver nothing is being held off.
    pub(crate) fn status<T: AirPlayReceiverSink>(&self, gadget: Option<&CarPlayWirelessGadget<T>>) -> PhoneControlStatus {
        PhoneControlStatus {
            user_disconnected: gadget.is_some_and(|gadget| gadget.is_user_disconnected()),
            priority_count: self.priority.load().ok().map(|phones| phones.len()),
        }
    }

    pub(crate) async fn tick<T: AirPlayReceiverSink>(&mut self, mut gadget: Option<&mut CarPlayWirelessGadget<T>>) {
        if Instant::now() < self.next_poll {
            return;
        }
        self.next_poll = Instant::now() + POLL_INTERVAL;
        let mut refresh = self.bonds.collect().await;
        match self.files.poll() {
            Some(Ok(request)) => {
                // Another controller (the WebUI) decides from here on.
                self.end_switch(SwitchEnd::Abandoned, gadget.as_deref_mut());
                refresh = true;
                let result = self.execute(request.command, gadget.as_deref_mut()).await;
                info!("Phone control request {}: {:?}", request.id, result);
                self.files.complete(Some(&request.id), result);
            }
            Some(Err(rejected)) => {
                warn!("Rejected phone control request: {}", rejected.error.code());
                self.files
                    .complete(rejected.id.as_deref(), Err(rejected.error));
            }
            None => {}
        }
        if let Some(action) = self.bridge.take_action() {
            self.run_action(action, gadget.as_deref_mut()).await;
            refresh = true;
        }
        // Reported after the queued action ran: a notice changes the list, and
        // so the generation that action was chosen on.
        if let Some(rejected) = self.bridge.take_rejection() {
            self.set_notice(if rejected == SubmitError::Busy { Notice::Busy } else { Notice::Stale });
            refresh = true;
        }
        self.advance_switch(gadget.as_deref_mut()).await;
        if self.notice.is_some_and(|(_, at)| at.elapsed() >= NOTICE_TTL) {
            self.notice = None;
            refresh = true;
        }
        let wanted = self.bridge.wanted_within(WANT_WINDOW);
        if wanted && let Some(rx) = gadget.as_deref() {
            self.bonds.refresh(rx.bluetooth_adapter());
        }
        if refresh || (wanted && Instant::now() >= self.next_snapshot) {
            self.next_snapshot = Instant::now() + SNAPSHOT_INTERVAL;
            self.publish_list(gadget.as_deref_mut());
        }
        let status = self.status(gadget.as_deref());
        if let Err(err) = self.files.publish(status) {
            warn!("Failed to write phone control status: {err}");
        }
    }

    /// The cached bond listing; see [`BondCache::current`].
    fn bonded(&self) -> Option<Option<Vec<Bonded>>> {
        #[cfg(test)]
        if let Some(fixed) = self.bonded.as_ref() {
            return Some(fixed.as_ref().map(|list| {
                list.iter()
                    .map(|d| Bonded {
                        addr: d.addr,
                        name: d.name.clone(),
                        connected: d.connected,
                    })
                    .collect()
            }));
        }
        self.bonds.current().map(|list| list.map(<[Bonded]>::to_vec))
    }

    /// The last phone to link and whether a session runs.
    fn link<T: AirPlayReceiverSink>(&self, gadget: &mut CarPlayWirelessGadget<T>) -> (Option<MacAddr6>, bool) {
        #[cfg(test)]
        if let Some(link) = self.link {
            return link;
        }
        (gadget.last_linked_phone(), gadget.has_session())
    }

    /// Rebuilds and publishes the picker's list from the receiver's state now
    /// and the cached bond listing. Returns its generation, or `None` before
    /// the first bond lookup has answered.
    fn publish_list<T: AirPlayReceiverSink>(&mut self, gadget: Option<&mut CarPlayWirelessGadget<T>>) -> Option<(u64, PhoneList)> {
        let gadget = gadget?;
        let bonded = self.bonded()?;
        let bonds_unavailable = bonded.is_none();
        // Only the bond database says which phones are paired. The priority
        // list only orders them: it can name phones whose bond is gone, so
        // without the database nothing is listed at all.
        let bonded = bonded.unwrap_or_default();
        let priority = self.priority.load().unwrap_or_default();
        let mut order: Vec<MacAddr6> = priority
            .iter()
            .copied()
            .filter(|mac| bonded.iter().any(|d| d.addr == *mac))
            .collect();
        for device in &bonded {
            if !order.contains(&device.addr) {
                order.push(device.addr);
            }
        }
        order.truncate(MAX_PHONES);
        let entries: Vec<PhoneEntry> = order
            .iter()
            .filter_map(|mac| bonded.iter().find(|d| d.addr == *mac))
            .map(|device| PhoneEntry {
                id: PhoneId(device.addr),
                name: device.name.as_deref().and_then(sanitize_name),
                connected: device.connected,
            })
            .collect();
        let listed = |mac: MacAddr6| entries.iter().any(|e| e.id.0 == mac);
        // The last-linked record outlives the link: only a running session or
        // the adapter's live link makes that phone the active one.
        let (last, session) = self.link(gadget);
        let active = last.filter(|mac| session || bonded.iter().any(|d| d.addr == *mac && d.connected));
        self.active_peer = active;
        // A switch to a phone whose bond went away cannot finish.
        if let Some(target) = self.switch.as_ref().map(|sw| sw.target)
            && !bonds_unavailable
            && !listed(target)
        {
            self.end_switch(SwitchEnd::Abandoned, Some(&mut *gadget));
        }
        let list = PhoneList {
            active: active.filter(|mac| listed(*mac)).map(PhoneId),
            linked: active.is_some() || session,
            held: gadget.is_user_disconnected(),
            switching: self.switch.as_ref().map(|sw| PhoneId(sw.target)).filter(|id| listed(id.0)),
            notice: self.notice.map(|(notice, _)| notice),
            bt_name: self.bt_name.clone(),
            bonds_unavailable,
            entries,
        };
        let generation = self.bridge.publish(list.clone());
        Some((generation, list))
    }

    /// Runs one picker action, but only against a list rebuilt right now: an
    /// action chosen on an older screen is dropped.
    async fn run_action<T: AirPlayReceiverSink>(&mut self, action: PhoneAction, mut gadget: Option<&mut CarPlayWirelessGadget<T>>) {
        let fresh = self.publish_list(gadget.as_deref_mut());
        let Some((generation, list)) = fresh else {
            self.set_notice(Notice::ActionFailed);
            return;
        };
        if generation != action.generation || !Self::still_offered(&action, &list) {
            self.set_notice(Notice::Stale);
            return;
        }
        let result = match (action.kind, action.id) {
            (ActionKind::Switch, _) if self.switch.is_some() => Err(PhoneControlError::Failed),
            (ActionKind::Switch, Some(PhoneId(mac))) => self.start_switch(mac, gadget.as_deref_mut()).await,
            (ActionKind::Resume, _) => self.execute(PhoneCommand::Resume, gadget.as_deref_mut()).await,
            (ActionKind::Disconnect, _) => {
                self.end_switch(SwitchEnd::Abandoned, gadget.as_deref_mut());
                match gadget.as_deref_mut() {
                    Some(rx) => self.disconnect(rx, self.active_peer).await,
                    None => Err(PhoneControlError::NoReceiver),
                }
            }
            (ActionKind::Forget, Some(PhoneId(mac))) => {
                self.end_switch(SwitchEnd::Abandoned, gadget.as_deref_mut());
                self.execute(PhoneCommand::Forget(mac), gadget.as_deref_mut()).await
            }
            // `still_offered` rejects these.
            (ActionKind::Switch | ActionKind::Forget, None) => Err(PhoneControlError::Failed),
        };
        info!("Phone picker action {:?}: {:?}", action.kind, result);
        match (result, action.kind) {
            (Ok(()), _) => {}
            (Err(_), ActionKind::Switch) => self.set_notice(Notice::SwitchFailed),
            (Err(_), _) => self.set_notice(Notice::ActionFailed),
        }
    }

    /// Whether the fresh list still offers the action. A forget needs a paired
    /// phone that is listed now, and a switch one that is not already active. A
    /// resume needs the hold. A disconnect needs no hold and the chosen phone
    /// to be the active one or, with no phone chosen, a session or link.
    fn still_offered(action: &PhoneAction, list: &PhoneList) -> bool {
        let listed = action.id.is_some_and(|id| list.entries.iter().any(|e| e.id == id));
        match action.kind {
            ActionKind::Forget => listed,
            ActionKind::Switch => listed && list.active != action.id,
            ActionKind::Resume => list.held && (listed || action.id.is_none()),
            ActionKind::Disconnect => {
                !list.held
                    && match action.id {
                        Some(id) => list.active == Some(id),
                        None => list.linked,
                    }
            }
        }
    }

    /// Holds connections, ends the session and drops the link to `peer`, the
    /// confirmed active phone, and no other.
    #[cfg(target_os = "linux")]
    async fn disconnect<T: AirPlayReceiverSink>(
        &mut self,
        gadget: &mut CarPlayWirelessGadget<T>,
        peer: Option<MacAddr6>,
    ) -> Result<(), PhoneControlError> {
        #[cfg(test)]
        let peer = {
            // No Bluetooth in tests: record the target instead of calling the backend.
            self.disconnected.push(peer);
            let _ = peer;
            None
        };
        let result = gadget.disconnect_phone_peer(peer).await;
        #[cfg(test)]
        let result = if self.disconnect_fails { Err(io::Error::other("test")) } else { result };
        result.map_err(|err| {
            warn!("Phone disconnect failed: {}", err.kind());
            PhoneControlError::Failed
        })
    }

    #[cfg(not(target_os = "linux"))]
    async fn disconnect<T: AirPlayReceiverSink>(
        &mut self,
        _gadget: &mut CarPlayWirelessGadget<T>,
        _peer: Option<MacAddr6>,
    ) -> Result<(), PhoneControlError> {
        Err(PhoneControlError::NoReceiver)
    }

    fn set_notice(&mut self, notice: Notice) {
        self.notice = Some((notice, Instant::now()));
    }

    /// Moves to one phone once: the receiver is told to page and invite only
    /// that phone, the active one (if any) is disconnected and connections
    /// resume. Nothing is written to the priority list, so a power loss
    /// mid-switch leaves the configured order as it was. If the disconnect
    /// fails, the selection is dropped and the hold is put back as it was.
    async fn start_switch<T: AirPlayReceiverSink>(
        &mut self,
        target: MacAddr6,
        gadget: Option<&mut CarPlayWirelessGadget<T>>,
    ) -> Result<(), PhoneControlError> {
        let Some(gadget) = gadget else {
            return Err(PhoneControlError::NoReceiver);
        };
        let was_held = gadget.is_user_disconnected();
        gadget.select_phone_once(target);
        if let Err(err) = self.disconnect(gadget, self.active_peer).await {
            gadget.clear_phone_selection();
            if !was_held {
                gadget.resume_phone_connections();
            }
            return Err(err);
        }
        gadget.resume_phone_connections();
        self.switch = Some(SwitchState {
            target,
            deadline: Instant::now() + SWITCH_TIMEOUT,
        });
        Ok(())
    }

    /// Ends the switch once the selected phone projects. A Bluetooth link to it
    /// is not enough: the session must be its own.
    async fn advance_switch<T: AirPlayReceiverSink>(&mut self, mut gadget: Option<&mut CarPlayWirelessGadget<T>>) {
        let Some(target) = self.switch.as_ref().map(|sw| sw.target) else {
            // Only a switch selects. A selection that outlived it is dropped.
            if let Some(rx) = gadget
                && rx.selected_phone().is_some()
            {
                rx.clear_phone_selection();
            }
            return;
        };
        let Some(rx) = gadget.as_deref_mut() else {
            self.end_switch(SwitchEnd::Abandoned, None::<&mut CarPlayWirelessGadget<T>>);
            return;
        };
        // A recreated receiver or a forget dropped the selection.
        if rx.selected_phone() != Some(target) {
            self.end_switch(SwitchEnd::Abandoned, gadget);
            return;
        }
        #[cfg(test)]
        let projecting = self.projecting.unwrap_or_else(|| rx.selected_phone_projecting());
        #[cfg(not(test))]
        let projecting = rx.selected_phone_projecting();
        let timed_out = self.switch.as_ref().is_some_and(|sw| Instant::now() >= sw.deadline);
        if projecting {
            self.end_switch(SwitchEnd::Connected, gadget);
        } else if timed_out {
            self.end_switch(SwitchEnd::Failed, gadget);
        }
    }

    /// Drops the receiver's one-time selection, so paging follows the
    /// configured order again.
    fn end_switch<T: AirPlayReceiverSink>(&mut self, end: SwitchEnd, gadget: Option<&mut CarPlayWirelessGadget<T>>) {
        let Some(sw) = self.switch.take() else {
            return;
        };
        if let Some(gadget) = gadget
            && gadget.selected_phone() == Some(sw.target)
        {
            gadget.clear_phone_selection();
        }
        if end == SwitchEnd::Failed {
            self.set_notice(Notice::SwitchFailed);
        }
    }

    async fn execute<T: AirPlayReceiverSink>(
        &self,
        command: PhoneCommand,
        gadget: Option<&mut CarPlayWirelessGadget<T>>,
    ) -> Result<(), PhoneControlError> {
        let failed = |err: &dyn std::fmt::Display| {
            warn!("Phone control command failed: {err}");
            PhoneControlError::Failed
        };
        match (command, gadget) {
            (PhoneCommand::SetPriority(phones), _) => {
                let entries: Vec<String> = phones.iter().map(ToString::to_string).collect();
                self.priority.set(&entries).map_err(|err| failed(&err))
            }
            (PhoneCommand::Resume, gadget) => {
                if let Some(gadget) = gadget {
                    gadget.resume_phone_connections();
                }
                Ok(())
            }
            #[cfg(target_os = "linux")]
            (PhoneCommand::Disconnect, Some(gadget)) => gadget.disconnect_phone().await.map_err(|err| failed(&err)),
            // A forget without Bluetooth would leave the bond in place.
            #[cfg(target_os = "linux")]
            (PhoneCommand::Forget(peer), Some(gadget)) if gadget.is_bluetooth_started() => {
                gadget.forget_phone(peer).await.map_err(|err| failed(&err))
            }
            _ => Err(PhoneControlError::NoReceiver),
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::fs;

    use catplay_carplay::{
        carplay_rx::sink::AirPlayServerShared,
        phone_control::{PHONE_CONTROL_FILE_NAME, PHONE_CONTROL_STATUS_FILE_NAME},
    };
    use catplay_hap::HomekitStorageFile;
    use catplay_util::Reconciler;

    use super::*;
    use crate::proxy_rpc::CarPlayRxSession;

    /// Tests that fix the bond list never need a real lookup.
    fn no_lookup() -> BondLookup {
        Arc::new(|_| Box::pin(async { Ok(None) }))
    }

    /// Never reconciled: no Bluetooth, network or D-Bus access.
    fn gadget() -> Reconciler<CarPlayWirelessGadget<CarPlayRxSession>> {
        CarPlayWirelessGadget::new(
            HomekitStorageFile::memory(),
            None,
            AirPlayServerShared::new(),
            "test",
            "hci-test",
            "iface-test",
            "ssid",
            None,
            false,
            None,
            None,
            CarPlayRxSession::reject,
        )
    }

    async fn send(
        runner: &mut PhoneControlRunner,
        dir: &Path,
        gadget: Option<&mut CarPlayWirelessGadget<CarPlayRxSession>>,
        request: &str,
    ) -> String {
        fs::write(dir.join(PHONE_CONTROL_FILE_NAME), request).unwrap();
        runner.next_poll = Instant::now();
        runner.tick(gadget).await;
        fs::read_to_string(dir.join(PHONE_CONTROL_STATUS_FILE_NAME)).unwrap()
    }

    fn status(id: &str, result: &str, error: &str, held: u8, count: usize) -> String {
        // The test numbers its requests consecutively from 1.
        let recent: Vec<String> = (1..=id.parse::<u32>().unwrap())
            .map(|id| id.to_string())
            .collect();
        format!(
            "v1\nid={id}\nresult={result}\nerror={error}\nuser_disconnected={held}\npriority_count={count}\nrecent_ids={}\n",
            recent.join(",")
        )
    }

    #[tokio::test]
    async fn drives_disconnect_resume_priority_and_replay() {
        let dir = std::env::temp_dir().join(format!("catplay-phone-control-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let store = PhonePriorityStore::new(dir.join("phone_priority.txt"));
        let mut runner = PhoneControlRunner::with_store(&dir, store.clone(), PhoneBridge::new(), "CatPlay", no_lookup());
        let mut rx = gadget();
        let disconnect = "v1\nid=1\ncommand=disconnect_phone\n";

        assert_eq!(
            send(&mut runner, &dir, Some(rx.child_mut()), disconnect).await,
            status("1", "ok", "", 1, 0)
        );
        assert!(rx.child_mut().is_user_disconnected());

        // A replayed id does not disconnect again, even after a resume.
        rx.child_mut().resume_phone_connections();
        assert_eq!(
            send(&mut runner, &dir, Some(rx.child_mut()), disconnect).await,
            status("1", "ok", "", 0, 0)
        );
        assert!(!rx.child_mut().is_user_disconnected());

        send(&mut runner, &dir, Some(rx.child_mut()), "v1\nid=2\ncommand=disconnect_phone\n").await;
        let resume = "v1\nid=3\ncommand=resume_phone_connections\n";
        assert_eq!(
            send(&mut runner, &dir, Some(rx.child_mut()), resume).await,
            status("3", "ok", "", 0, 0)
        );

        let priority = "v1\nid=4\ncommand=set_phone_priority\nmac=02:11:22:33:44:02\nmac=02:11:22:33:44:01\n";
        assert_eq!(send(&mut runner, &dir, None, priority).await, status("4", "ok", "", 0, 2));
        assert_eq!(store.load().unwrap()[0].to_string(), "02:11:22:33:44:02");

        // Bluetooth is not started, so the bond could not be removed.
        let forget = "v1\nid=5\ncommand=forget_phone\nmac=02:11:22:33:44:02\n";
        assert_eq!(
            send(&mut runner, &dir, Some(rx.child_mut()), forget).await,
            status("5", "error", "no_receiver", 0, 2)
        );
        let disconnect = "v1\nid=6\ncommand=disconnect_phone\n";
        assert_eq!(
            send(&mut runner, &dir, None, disconnect).await,
            status("6", "error", "no_receiver", 0, 2)
        );
        assert_eq!(
            send(&mut runner, &dir, None, "v1\nid=7\ncommand=nope\n").await,
            status("7", "error", "unknown_command", 0, 2)
        );
        fs::remove_dir_all(dir).unwrap();
    }

    // ---- phone picker authority ----

    use catplay_bt::PairedDevice;
    use catplay_carplay::phone_priority::PhonePriorityStore as Store;

    fn mac(last: u8) -> MacAddr6 {
        MacAddr6::new(2, 0x11, 0x22, 0x33, 0x44, last)
    }

    fn bonded(last: u8, connected: bool) -> PairedDevice {
        PairedDevice {
            addr: mac(last),
            name: Some(format!("Phone {last}")),
            connected,
        }
    }

    struct Fixture {
        dir: std::path::PathBuf,
        runner: PhoneControlRunner,
        store: Store,
        bridge: Arc<PhoneBridge>,
        rx: Reconciler<CarPlayWirelessGadget<CarPlayRxSession>>,
    }

    impl Fixture {
        fn new(name: &str, priority: &[u8], devices: Vec<PairedDevice>) -> Self {
            let dir = std::env::temp_dir().join(format!("catplay-picker-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let store = Store::new(dir.join("phone_priority.txt"));
            let text: Vec<String> = priority.iter().map(|m| mac(*m).to_string()).collect();
            store.set(&text).unwrap();
            let bridge = PhoneBridge::new();
            let mut runner = PhoneControlRunner::with_store(&dir, store.clone(), bridge.clone(), "CatPlay", no_lookup());
            runner.bonded = Some(Some(devices));
            bridge.want();
            Self {
                dir,
                runner,
                store,
                bridge,
                rx: gadget(),
            }
        }

        async fn tick(&mut self) {
            self.runner.next_poll = Instant::now();
            self.runner.next_snapshot = Instant::now();
            self.bridge.want();
            self.runner.tick(Some(self.rx.child_mut())).await;
        }

        fn devices(&mut self, devices: Vec<PairedDevice>) {
            self.runner.bonded = Some(Some(devices));
        }

        fn order(&self) -> Vec<MacAddr6> {
            self.store.load().unwrap()
        }

        async fn act(&mut self, last: u8, kind: ActionKind, generation: u64) {
            self.bridge
                .submit(PhoneAction {
                    generation,
                    id: Some(PhoneId(mac(last))),
                    kind,
                })
                .unwrap();
            self.tick().await;
        }

        fn snapshot(&self) -> crate::phone_picker::Snapshot {
            self.bridge.snapshot().expect("published")
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn three() -> Vec<PairedDevice> {
        vec![bonded(1, true), bonded(2, false), bonded(3, false)]
    }

    #[tokio::test]
    async fn list_follows_the_priority_order_then_unlisted_bonds() {
        let mut f = Fixture::new("order", &[2, 9], three());
        f.tick().await;
        let list = f.snapshot().list;
        let ids: Vec<_> = list.entries.iter().map(|e| e.id.0).collect();
        // 9 is in the priority file but not paired, so it is not offered.
        assert_eq!(ids, vec![mac(2), mac(1), mac(3)]);
        assert_eq!(list.entries[0].name.as_deref(), Some("Phone 2"));
        assert!(list.entries[1].connected);
        assert_eq!(list.bt_name, "CatPlay");
        assert!(!list.held);
    }

    #[tokio::test]
    async fn nothing_is_published_until_the_picker_asks() {
        let dir = std::env::temp_dir().join(format!("catplay-picker-idle-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let bridge = PhoneBridge::new();
        let mut runner = PhoneControlRunner::with_store(&dir, Store::new(dir.join("p.txt")), bridge.clone(), "CatPlay", no_lookup());
        runner.bonded = Some(Some(vec![bonded(1, false)]));
        let mut rx = gadget();
        runner.tick(Some(rx.child_mut())).await;
        assert!(bridge.snapshot().is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn empty_and_many_lists_are_bounded() {
        let mut f = Fixture::new("empty", &[], vec![]);
        f.tick().await;
        assert!(f.snapshot().list.entries.is_empty());
        f.devices((1..=60).map(|i| bonded(i, false)).collect());
        f.tick().await;
        assert_eq!(f.snapshot().list.entries.len(), crate::phone_picker::MAX_PHONES);
        let mut long = bonded(1, false);
        long.name = Some("x".repeat(300));
        f.devices(vec![long]);
        f.tick().await;
        assert_eq!(f.snapshot().list.entries[0].name.as_ref().unwrap().chars().count(), crate::phone_picker::MAX_NAME_CHARS);
    }

    #[tokio::test]
    async fn without_a_bond_database_no_saved_phone_is_offered() {
        let mut f = Fixture::new("kernel", &[4, 5], vec![]);
        f.runner.bonded = Some(None);
        f.tick().await;
        let snapshot = f.snapshot();
        assert!(snapshot.list.bonds_unavailable);
        assert!(snapshot.list.entries.is_empty());
        assert_eq!(snapshot.list.active, None);
        let before = f.bytes();
        // An action naming a saved priority entry is never carried out.
        for kind in [ActionKind::Switch, ActionKind::Forget, ActionKind::Disconnect] {
            f.act(4, kind, f.snapshot().generation).await;
            assert_eq!(f.snapshot().list.notice, Some(Notice::Stale), "{kind:?}");
            assert_eq!(f.selected(), None);
            assert!(!f.rx.child_mut().is_user_disconnected());
        }
        assert_eq!(f.bytes(), before);
    }

    #[tokio::test]
    async fn without_a_bond_database_resume_and_disconnect_stay_reachable() {
        let mut f = Fixture::new("kernel-hold", &[4], vec![]);
        f.runner.bonded = Some(None);
        // Nothing linked: a listless disconnect is not on offer.
        f.tick().await;
        let generation = f.snapshot().generation;
        f.bridge
            .submit(PhoneAction { generation, id: None, kind: ActionKind::Disconnect })
            .unwrap();
        f.tick().await;
        assert!(!f.rx.child_mut().is_user_disconnected());
        assert_eq!(f.snapshot().list.notice, Some(Notice::Stale));

        // A deliberate disconnect from the WebUI is held; resume is offered.
        send(&mut f.runner, &f.dir, Some(f.rx.child_mut()), "v1\nid=1\ncommand=disconnect_phone\n").await;
        f.tick().await;
        let snapshot = f.snapshot();
        assert!(snapshot.list.held && snapshot.list.bonds_unavailable);
        f.bridge
            .submit(PhoneAction { generation: snapshot.generation, id: None, kind: ActionKind::Resume })
            .unwrap();
        f.tick().await;
        assert!(!f.rx.child_mut().is_user_disconnected());
        assert!(!f.snapshot().list.held);
    }

    #[tokio::test]
    async fn a_stale_priority_file_is_never_offered() {
        // 4 and 5 were forgotten outside CatPlay; only 1 is still bonded.
        let mut f = Fixture::new("stale-file", &[4, 5, 1], vec![bonded(1, false)]);
        f.tick().await;
        let list = f.snapshot().list;
        assert!(!list.bonds_unavailable);
        let ids: Vec<_> = list.entries.iter().map(|e| e.id.0).collect();
        assert_eq!(ids, vec![mac(1)]);
        f.switch_to(4).await;
        assert_eq!(f.selected(), None);
        assert_eq!(f.snapshot().list.notice, Some(Notice::Stale));
    }

    impl Fixture {
        fn bytes(&self) -> Vec<u8> {
            fs::read(self.store.path()).unwrap()
        }

        fn selected(&mut self) -> Option<MacAddr6> {
            self.rx.child_mut().selected_phone()
        }

        async fn switch_to(&mut self, last: u8) {
            let generation = self.snapshot().generation;
            self.act(last, ActionKind::Switch, generation).await;
        }
    }

    #[tokio::test]
    async fn a_switch_never_writes_the_priority_file() {
        let mut f = Fixture::new("switch", &[1, 2, 3], three());
        f.tick().await;
        let before = f.bytes();
        f.switch_to(3).await;
        // Disconnected once, connections resumed, only 3 paged and invited.
        assert!(!f.rx.child_mut().is_user_disconnected());
        assert_eq!(f.selected(), Some(mac(3)));
        assert_eq!(f.bytes(), before);
        assert_eq!(f.snapshot().list.switching, Some(PhoneId(mac(3))));
        // The bond list reports 3 connected, but no session of its own yet.
        f.devices(vec![bonded(1, false), bonded(2, false), bonded(3, true)]);
        f.tick().await;
        assert!(f.runner.switch.is_some());
        assert_eq!(f.bytes(), before);
        f.runner.projecting = Some(true);
        f.tick().await;
        assert!(f.runner.switch.is_none());
        assert_eq!(f.selected(), None);
        assert_eq!(f.snapshot().list.switching, None);
        assert_eq!(f.bytes(), before);
    }

    #[tokio::test]
    async fn a_full_list_keeps_all_sixteen_phones() {
        let all: Vec<u8> = (1..=16).collect();
        let mut f = Fixture::new("full", &all, all.iter().map(|i| bonded(*i, *i == 1)).collect());
        f.tick().await;
        let before = f.bytes();
        f.switch_to(16).await;
        assert_eq!(f.selected(), Some(mac(16)));
        f.runner.projecting = Some(true);
        f.tick().await;
        assert_eq!(f.bytes(), before);
        assert_eq!(f.order().len(), 16);
    }

    #[tokio::test]
    async fn a_switch_that_never_projects_is_given_up_and_reported() {
        let mut f = Fixture::new("failed", &[1, 2], vec![bonded(1, true), bonded(2, false)]);
        f.tick().await;
        let before = f.bytes();
        f.switch_to(2).await;
        // Bluetooth alone never counts.
        f.devices(vec![bonded(1, false), bonded(2, true)]);
        f.tick().await;
        assert!(f.runner.switch.is_some());
        f.runner.switch.as_mut().unwrap().deadline = Instant::now() - Duration::from_secs(1);
        f.tick().await;
        assert!(f.runner.switch.is_none());
        assert_eq!(f.selected(), None);
        assert_eq!(f.bytes(), before);
        f.tick().await;
        assert_eq!(f.snapshot().list.notice, Some(Notice::SwitchFailed));
    }

    #[tokio::test]
    async fn a_failed_disconnect_leaves_no_selection() {
        let mut f = Fixture::new("nodisc", &[1, 2], vec![bonded(1, true), bonded(2, false)]);
        f.tick().await;
        let before = f.bytes();
        let generation = f.snapshot().generation;
        // No receiver: the switch cannot be done.
        f.runner.next_poll = Instant::now();
        f.bridge
            .submit(PhoneAction {
                generation,
                id: Some(PhoneId(mac(2))),
                kind: ActionKind::Switch,
            })
            .unwrap();
        f.runner.tick::<CarPlayRxSession>(None).await;
        assert!(f.runner.switch.is_none());
        assert_eq!(f.selected(), None);
        assert_eq!(f.bytes(), before);
    }

    #[tokio::test]
    async fn a_webui_command_during_a_switch_ends_it() {
        let mut f = Fixture::new("race", &[1, 2, 3], three());
        f.tick().await;
        f.switch_to(3).await;
        assert!(f.runner.switch.is_some());
        let request = "v1\nid=1\ncommand=set_phone_priority\nmac=02:11:22:33:44:02\nmac=02:11:22:33:44:01\n";
        fs::write(f.dir.join(PHONE_CONTROL_FILE_NAME), request).unwrap();
        f.tick().await;
        assert!(f.runner.switch.is_none());
        assert_eq!(f.selected(), None);
        assert_eq!(f.order(), vec![mac(2), mac(1)]);
        f.runner.projecting = Some(true);
        f.tick().await;
        assert_eq!(f.order(), vec![mac(2), mac(1)]);
    }

    #[tokio::test]
    async fn web_edits_of_the_file_during_a_switch_are_kept() {
        let mut f = Fixture::new("edits", &[1, 2, 3], three());
        f.tick().await;
        f.switch_to(3).await;
        // Several edits while the switch runs, each written straight to the file.
        f.store.set(&[mac(2).to_string()]).unwrap();
        f.tick().await;
        f.store.set(&[mac(3).to_string(), mac(1).to_string()]).unwrap();
        let edited = f.bytes();
        f.tick().await;
        assert!(f.runner.switch.is_some());
        assert_eq!(f.bytes(), edited);
        f.runner.projecting = Some(true);
        f.tick().await;
        assert!(f.runner.switch.is_none());
        assert_eq!(f.bytes(), edited);
        // An edit after the switch is not undone either.
        f.store.set(&[mac(1).to_string()]).unwrap();
        f.tick().await;
        assert_eq!(f.order(), vec![mac(1)]);
    }

    #[tokio::test]
    async fn a_second_switch_waits_and_a_disconnect_cancels_the_first() {
        let mut f = Fixture::new("second", &[1, 2, 3], three());
        f.runner.link = Some((Some(mac(1)), true));
        f.tick().await;
        f.switch_to(2).await;
        f.switch_to(3).await;
        assert_eq!(f.selected(), Some(mac(2)));
        f.tick().await;
        assert_eq!(f.snapshot().list.notice, Some(Notice::SwitchFailed));
        let generation = f.snapshot().generation;
        f.act(1, ActionKind::Disconnect, generation).await;
        assert!(f.runner.switch.is_none());
        assert_eq!(f.selected(), None);
        assert!(f.rx.child_mut().is_user_disconnected());
    }

    #[tokio::test]
    async fn a_lost_selection_ends_the_switch_without_a_failure() {
        let mut f = Fixture::new("lost", &[1, 2], vec![bonded(1, true), bonded(2, false)]);
        f.tick().await;
        f.switch_to(2).await;
        // For example, the receiver was recreated.
        f.rx.child_mut().clear_phone_selection();
        f.tick().await;
        assert!(f.runner.switch.is_none());
        f.tick().await;
        assert_eq!(f.snapshot().list.notice, None);
    }

    #[tokio::test]
    async fn an_action_from_an_older_list_is_dropped() {
        let mut f = Fixture::new("stale", &[1, 2], vec![bonded(1, true), bonded(2, false)]);
        f.tick().await;
        let generation = f.snapshot().generation;
        // A phone paired through the WebUI after the screen was drawn.
        f.devices(vec![bonded(1, true), bonded(2, false), bonded(4, false)]);
        f.act(2, ActionKind::Switch, generation).await;
        assert_eq!(f.order(), vec![mac(1), mac(2)]);
        assert!(f.runner.switch.is_none());
        f.tick().await;
        assert_eq!(f.snapshot().list.notice, Some(Notice::Stale));
        // The bridge refuses it outright once the list has moved.
        assert_eq!(
            f.bridge.submit(PhoneAction {
                generation,
                id: Some(PhoneId(mac(2))),
                kind: ActionKind::Switch
            }),
            Err(crate::phone_picker::SubmitError::Stale)
        );
    }

    #[tokio::test]
    async fn an_action_for_a_forgotten_phone_is_dropped() {
        let mut f = Fixture::new("gone", &[1, 2], vec![bonded(1, true), bonded(2, false)]);
        f.tick().await;
        let generation = f.snapshot().generation;
        f.devices(vec![bonded(1, true), bonded(2, false)]);
        f.act(5, ActionKind::Disconnect, generation).await;
        assert!(!f.rx.child_mut().is_user_disconnected());
    }

    #[tokio::test]
    async fn disconnect_holds_and_resume_releases() {
        let mut f = Fixture::new("hold", &[1, 2], vec![bonded(1, true), bonded(2, false)]);
        f.runner.link = Some((Some(mac(1)), false));
        f.tick().await;
        let generation = f.snapshot().generation;
        f.act(1, ActionKind::Disconnect, generation).await;
        assert!(f.rx.child_mut().is_user_disconnected());
        f.tick().await;
        let snapshot = f.snapshot();
        assert!(snapshot.list.held);
        f.act(1, ActionKind::Resume, snapshot.generation).await;
        assert!(!f.rx.child_mut().is_user_disconnected());
        assert_eq!(f.order(), vec![mac(1), mac(2)]);
    }

    #[tokio::test]
    async fn forgetting_needs_bluetooth_and_never_happens_by_switching() {
        let mut f = Fixture::new("forget", &[1, 2], vec![bonded(1, true), bonded(2, false)]);
        f.tick().await;
        let generation = f.snapshot().generation;
        f.act(2, ActionKind::Forget, generation).await;
        // The test receiver has no Bluetooth, so nothing was removed and the
        // driver is told.
        f.tick().await;
        let list = f.snapshot().list;
        assert_eq!(list.notice, Some(Notice::ActionFailed));
        assert_eq!(list.entries.len(), 2);
        assert_eq!(f.order(), vec![mac(1), mac(2)]);
    }

    #[tokio::test]
    async fn a_repaired_phone_is_offered_again() {
        let mut f = Fixture::new("repair", &[1, 2], vec![bonded(1, true)]);
        f.tick().await;
        assert_eq!(f.snapshot().list.entries.len(), 1);
        f.devices(vec![bonded(1, true), bonded(2, false)]);
        f.tick().await;
        let ids: Vec<_> = f.snapshot().list.entries.iter().map(|e| e.id.0).collect();
        assert_eq!(ids, vec![mac(1), mac(2)]);
    }

    #[tokio::test]
    async fn runner_logs_and_debug_carry_no_phone_identity() {
        let mut f = Fixture::new("debug", &[1], vec![bonded(1, true)]);
        f.tick().await;
        let text = format!("{:?}", f.snapshot());
        assert!(!text.contains("Phone 1") && !text.to_lowercase().contains("44:01"));
    }

    // ---- review findings on rev/1 ----

    #[tokio::test]
    async fn a_switch_whose_disconnect_fails_resumes_connections() {
        let mut f = Fixture::new("discfail", &[1, 2], vec![bonded(1, true), bonded(2, false)]);
        f.runner.link = Some((Some(mac(1)), true));
        f.runner.disconnect_fails = true;
        f.tick().await;
        let before = f.bytes();
        f.switch_to(2).await;
        assert_eq!(f.runner.disconnected, vec![Some(mac(1))]);
        assert!(!f.rx.child_mut().is_user_disconnected(), "a failed switch must not leave connections held");
        assert!(f.runner.switch.is_none());
        assert_eq!(f.selected(), None);
        assert_eq!(f.bytes(), before);
        f.tick().await;
        assert_eq!(f.snapshot().list.notice, Some(Notice::SwitchFailed));
        assert!(!f.snapshot().list.held);
    }

    #[tokio::test]
    async fn a_failed_switch_keeps_an_earlier_hold() {
        let mut f = Fixture::new("heldfail", &[1, 2], vec![bonded(1, false), bonded(2, false)]);
        send(&mut f.runner, &f.dir, Some(f.rx.child_mut()), "v1\nid=1\ncommand=disconnect_phone\n").await;
        f.runner.disconnect_fails = true;
        f.tick().await;
        assert!(f.snapshot().list.held);
        f.switch_to(2).await;
        assert!(f.rx.child_mut().is_user_disconnected());
        assert_eq!(f.selected(), None);
    }

    #[tokio::test]
    async fn an_idle_switch_touches_no_link() {
        // Phone 1 linked earlier, but has neither a session nor a link now.
        let mut f = Fixture::new("idle", &[1, 2], vec![bonded(1, false), bonded(2, false)]);
        f.runner.link = Some((Some(mac(1)), false));
        f.tick().await;
        let before = f.bytes();
        f.switch_to(2).await;
        assert_eq!(f.runner.disconnected, vec![None]);
        assert!(f.runner.switch.is_some());
        assert_eq!(f.selected(), Some(mac(2)));
        assert!(!f.rx.child_mut().is_user_disconnected());
        assert_eq!(f.bytes(), before);
    }

    #[tokio::test]
    async fn a_phone_that_linked_earlier_is_not_active() {
        let mut f = Fixture::new("earlier", &[1, 2], vec![bonded(1, false), bonded(2, false)]);
        f.runner.link = Some((Some(mac(1)), false));
        f.tick().await;
        let list = f.snapshot().list;
        assert_eq!((list.active, list.linked), (None, false));
        f.act(1, ActionKind::Disconnect, f.snapshot().generation).await;
        assert!(!f.rx.child_mut().is_user_disconnected());
        assert!(f.runner.disconnected.is_empty());
        assert_eq!(f.snapshot().list.notice, Some(Notice::Stale));
        // A live link confirms it.
        f.devices(vec![bonded(1, true), bonded(2, false)]);
        f.tick().await;
        assert_eq!(f.snapshot().list.active, Some(PhoneId(mac(1))));
        // So does a running session.
        f.devices(vec![bonded(1, false), bonded(2, false)]);
        f.runner.link = Some((Some(mac(1)), true));
        f.tick().await;
        assert_eq!(f.snapshot().list.active, Some(PhoneId(mac(1))));
        // A Bluetooth link to another phone does not make that one active.
        f.devices(vec![bonded(1, false), bonded(2, true)]);
        f.runner.link = Some((Some(mac(1)), false));
        f.tick().await;
        assert_eq!(f.snapshot().list.active, None);
    }

    #[tokio::test]
    async fn disconnect_is_bound_to_the_active_phone() {
        // 1 projects; 2 also has a Bluetooth link.
        let mut f = Fixture::new("bound", &[1, 2], vec![bonded(1, true), bonded(2, true)]);
        f.runner.link = Some((Some(mac(1)), true));
        f.tick().await;
        f.act(2, ActionKind::Disconnect, f.snapshot().generation).await;
        assert!(!f.rx.child_mut().is_user_disconnected());
        assert!(f.runner.disconnected.is_empty());
        assert_eq!(f.snapshot().list.notice, Some(Notice::Stale));
        f.act(1, ActionKind::Disconnect, f.snapshot().generation).await;
        assert!(f.rx.child_mut().is_user_disconnected());
        assert_eq!(f.runner.disconnected, vec![Some(mac(1))]);
    }

    #[tokio::test]
    async fn the_active_phone_cannot_be_switched_to() {
        let mut f = Fixture::new("self", &[1, 2], vec![bonded(1, true), bonded(2, false)]);
        f.runner.link = Some((Some(mac(1)), true));
        f.tick().await;
        f.switch_to(1).await;
        assert!(f.runner.switch.is_none());
        assert!(f.runner.disconnected.is_empty());
        assert_eq!(f.snapshot().list.notice, Some(Notice::Stale));
    }

    #[tokio::test]
    async fn a_refused_press_is_reported() {
        let mut f = Fixture::new("refused", &[1, 2, 3], three());
        f.tick().await;
        let generation = f.snapshot().generation;
        let action = |last, generation| PhoneAction {
            generation,
            id: Some(PhoneId(mac(last))),
            kind: ActionKind::Switch,
        };
        f.bridge.submit(action(2, generation)).unwrap();
        assert_eq!(f.bridge.submit(action(3, generation)), Err(crate::phone_picker::SubmitError::Busy));
        f.tick().await;
        assert_eq!(f.selected(), Some(mac(2)));
        assert_eq!(f.snapshot().list.notice, Some(Notice::Busy));
        assert_eq!(
            f.bridge.submit(action(3, generation.wrapping_sub(1))),
            Err(crate::phone_picker::SubmitError::Stale)
        );
        f.tick().await;
        assert_eq!(f.snapshot().list.notice, Some(Notice::Stale));
    }

    #[tokio::test]
    async fn a_selection_without_a_switch_is_dropped() {
        let mut f = Fixture::new("orphan", &[1, 2], vec![bonded(1, false), bonded(2, false)]);
        f.tick().await;
        f.rx.child_mut().select_phone_once(mac(2));
        f.tick().await;
        assert_eq!(f.selected(), None);
    }

    #[tokio::test]
    async fn a_switch_to_a_phone_whose_bond_went_away_is_abandoned() {
        let mut f = Fixture::new("unbonded", &[1, 2, 3], three());
        f.tick().await;
        f.switch_to(3).await;
        assert_eq!(f.selected(), Some(mac(3)));
        f.devices(vec![bonded(1, true), bonded(2, false)]);
        f.tick().await;
        assert!(f.runner.switch.is_none());
        assert_eq!(f.selected(), None);
        assert_eq!(f.snapshot().list.switching, None);
    }

    // ---- bond lookups run beside the render path, bounded ----

    type Answers = Arc<std::sync::Mutex<std::collections::VecDeque<io::Result<Option<Vec<PairedDevice>>>>>>;

    /// Answers lookups in order; with nothing queued, never answers.
    fn scripted(answers: &Answers) -> BondLookup {
        let answers = answers.clone();
        Arc::new(move |_| {
            let next = answers.lock().unwrap().pop_front();
            Box::pin(async move {
                match next {
                    Some(answer) => answer,
                    None => std::future::pending().await,
                }
            })
        })
    }

    impl Fixture {
        fn looked_up(name: &str, priority: &[u8], lookup: BondLookup, timeout: Duration) -> Self {
            let mut f = Self::new(name, priority, vec![]);
            f.runner.bonded = None;
            f.runner.bonds = BondCache::new(lookup);
            f.runner.bonds.timeout = timeout;
            f
        }

        /// Lets the lookup task finish, then ticks.
        async fn settle(&mut self) {
            for _ in 0..10_000 {
                if self.runner.bonds.task.as_ref().is_none_or(|task| task.is_finished()) {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert!(self.runner.bonds.task.as_ref().is_none_or(|task| task.is_finished()));
            self.tick().await;
        }

        fn lookup_again(&mut self) {
            self.runner.bonds.next = Instant::now();
        }
    }

    #[tokio::test]
    async fn a_hung_bond_lookup_never_blocks_the_tick() {
        let answers = Answers::default();
        let mut f = Fixture::looked_up("hung", &[1], scripted(&answers), Duration::from_secs(3600));
        tokio::time::timeout(Duration::from_secs(5), f.tick()).await.expect("tick returned");
        tokio::time::timeout(Duration::from_secs(5), f.tick()).await.expect("tick returned");
        assert!(f.runner.bonds.task.as_ref().is_some_and(|task| !task.is_finished()));
        // No answer yet: nothing is offered, not even a guess.
        assert!(f.bridge.snapshot().is_none());
    }

    #[tokio::test]
    async fn a_timed_out_lookup_shows_the_bonds_unavailable() {
        let answers = Answers::default();
        let mut f = Fixture::looked_up("timeout", &[1], scripted(&answers), Duration::ZERO);
        f.tick().await;
        f.settle().await;
        let list = f.snapshot().list;
        assert!(list.bonds_unavailable);
        assert!(list.entries.is_empty());
    }

    #[tokio::test]
    async fn a_good_listing_outlives_a_failed_lookup_then_ages_out() {
        let answers = Answers::default();
        answers.lock().unwrap().push_back(Ok(Some(vec![bonded(1, false)])));
        answers.lock().unwrap().push_back(Err(io::Error::other("dbus")));
        let mut f = Fixture::looked_up("aging", &[1], scripted(&answers), Duration::from_secs(3600));
        f.tick().await;
        f.settle().await;
        let ids: Vec<_> = f.snapshot().list.entries.iter().map(|e| e.id.0).collect();
        assert_eq!(ids, vec![mac(1)]);
        f.lookup_again();
        f.tick().await;
        f.settle().await;
        assert!(answers.lock().unwrap().is_empty());
        assert!(!f.snapshot().list.bonds_unavailable);
        assert_eq!(f.snapshot().list.entries.len(), 1);
        // Too old to be trusted.
        let at = &mut f.runner.bonds.known.as_mut().unwrap().0;
        *at -= BONDS_MAX_AGE + Duration::from_secs(1);
        f.tick().await;
        assert!(f.snapshot().list.bonds_unavailable);
        assert!(f.snapshot().list.entries.is_empty());
    }

    #[tokio::test]
    async fn the_kernel_backend_answer_is_no_database() {
        let answers = Answers::default();
        answers.lock().unwrap().push_back(Ok(None));
        let mut f = Fixture::looked_up("nodb", &[1], scripted(&answers), Duration::from_secs(3600));
        f.tick().await;
        f.settle().await;
        assert!(f.snapshot().list.bonds_unavailable);
    }
}
