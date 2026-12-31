//! Applies the file-based phone commands of [`catplay_carplay::phone_control`]
//! to the running wireless receiver.

use std::{
    path::Path,
    time::{Duration, Instant},
};

use catplay_carplay::{
    carplay_rx::AirPlayReceiverSink,
    phone_control::{PhoneCommand, PhoneControlError, PhoneControlFiles, PhoneControlStatus},
    phone_priority::PhonePriorityStore,
};
use catplay_carplay_rx_gadget::CarPlayWirelessGadget;
use log::{info, warn};

const POLL_INTERVAL: Duration = Duration::from_millis(500);

pub(crate) struct PhoneControlRunner {
    files: PhoneControlFiles,
    /// Must be the list the receiver itself uses.
    priority: PhonePriorityStore,
    next_poll: Instant,
}

impl PhoneControlRunner {
    pub(crate) fn new(persist_dir: &Path) -> Self {
        Self::with_store(persist_dir, PhonePriorityStore::default())
    }

    fn with_store(persist_dir: &Path, priority: PhonePriorityStore) -> Self {
        Self {
            files: PhoneControlFiles::new(persist_dir),
            priority,
            next_poll: Instant::now(),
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
        match self.files.poll() {
            Some(Ok(request)) => {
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
        let status = self.status(gadget.as_deref());
        if let Err(err) = self.files.publish(status) {
            warn!("Failed to write phone control status: {err}");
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
        let mut runner = PhoneControlRunner::with_store(&dir, store.clone());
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
}
