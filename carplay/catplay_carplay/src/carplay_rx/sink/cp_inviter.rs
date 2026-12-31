use std::{io, time::Duration};

use catplay_bonjour::{Bonjour, BonjourEntryHandle, BonjourLiveCache, BonjourType};
use catplay_util::{AbortOnDropHandle, sleep, spawn};
use log::debug;
use macaddr::MacAddr6;
use tokio::select;

use crate::{
    ctrl::{CarPlayCtrlBonjourEntry, CarPlayCtrlClient},
    phone_priority::PhonePriorityStore,
};

/// Unauthenticated DNS-SD evidence on the scoped receiver interface.
/// Absence is not proof that a phone is offline, and a matching ID is not
/// proof of pairing, authenticated identity or projection readiness.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PhoneAdvertisement {
    ObserverUnavailable,
    NotObserved,
    Advertised,
    Ambiguous,
}

#[derive(Clone)]
pub(super) struct PhoneDiscovery(BonjourLiveCache<CarPlayCtrlBonjourEntry>);

impl PhoneDiscovery {
    pub(super) fn new(bonjour: &Bonjour) -> Self {
        Self(bonjour.watch::<CarPlayCtrlBonjourEntry>())
    }

    pub(super) fn status(&self, peer: MacAddr6) -> PhoneAdvertisement {
        if self.0.has_changed().is_err() {
            return PhoneAdvertisement::ObserverUnavailable;
        }
        advertisement_status(self.0.borrow().values().map(|phone| phone.entry.data.id.as_str()), peer)
    }
}

fn advertisement_status<'a>(ids: impl Iterator<Item = &'a str>, peer: MacAddr6) -> PhoneAdvertisement {
    match ids.filter(|id| id.parse::<MacAddr6>().ok() == Some(peer)).take(2).count() {
        0 => PhoneAdvertisement::NotObserved,
        1 => PhoneAdvertisement::Advertised,
        _ => PhoneAdvertisement::Ambiguous,
    }
}

/// Keeps sending CarPlay invites to iPhones, until the struct is dropped.
pub struct CarPlayInviter {
    _bonjour: Bonjour,
    _entry: BonjourEntryHandle,
    _mac_addr: MacAddr6,
    target_peer: Option<MacAddr6>,
    _task: AbortOnDropHandle<()>,
}

impl CarPlayInviter {
    pub fn new(iface: &str, mac_addr: MacAddr6, entry: BonjourEntryHandle) -> io::Result<Self> {
        let bonjour = Bonjour::with_iface(iface, BonjourType::Ipv6AndIpv4)?;
        Ok(Self::with_bonjour(&bonjour, mac_addr, entry))
    }

    pub fn with_bonjour(bonjour: &Bonjour, mac_addr: MacAddr6, entry: BonjourEntryHandle) -> Self {
        Self::with_target(bonjour, mac_addr, entry, None)
    }

    pub(super) fn with_target(bonjour: &Bonjour, mac_addr: MacAddr6, entry: BonjourEntryHandle, target_peer: Option<MacAddr6>) -> Self {
        Self::with_discovery(bonjour, mac_addr, entry, target_peer, PhoneDiscovery::new(bonjour))
    }

    pub(super) fn with_discovery(
        bonjour: &Bonjour, mac_addr: MacAddr6, entry: BonjourEntryHandle,
        target_peer: Option<MacAddr6>, discovery: PhoneDiscovery,
    ) -> Self {
        let task = spawn(Self::work(discovery, mac_addr, entry.clone(), target_peer));

        Self {
            _bonjour: bonjour.clone(),
            _task: task,
            _mac_addr: mac_addr,
            target_peer,
            _entry: entry,
        }
    }

    pub(super) fn target_peer(&self) -> Option<MacAddr6> { self.target_peer }

    async fn work(discovery: PhoneDiscovery, mac_addr: MacAddr6, entry: BonjourEntryHandle, target_peer: Option<MacAddr6>) {
        const TIMEOUT: Duration = Duration::from_secs(3);
        const MAX_ATTEMPTS: usize = 5;
        const RETRY_DELAY: Duration = Duration::from_millis(1000);

        // Note that some OEMs in Wi-Fi mode perform their own "stack ranking" if there are multiple phones in the network before inviting ?

        debug!("Watching for clients");
        let mut recv = discovery.0;

        // Possibly sleep here after watch is started to differentiate between 1 vs >1 phones on first iteration?

        'discover: loop {
            let b = recv.borrow_and_update().clone();
            // Re-read so that edits apply without a restart. A pinned target ignores the list.
            let priority = match target_peer {
                None => PhonePriorityStore::default().load().unwrap_or_default(),
                Some(_) => Vec::new(),
            };
            let phone = select_peer(b.iter(), target_peer, &priority, |phone| phone.1.entry.data.id.as_str());

            if let Some(phone) = phone {
                // For some reason, iPhone often loses or discards our initial Bonjour advertisement
                // and then invites get accepted but never result in any connections.
                // This is easily reproducible if Wi-Fi connects before Bluetooth does,
                // and restarting Wi-Fi on iPhone's side results in immediate connection...
                //
                // Best-effort: force advertisement before inviting. Backends that
                // own refresh/TTL (native Windows DNS-SD, mdns-sd) report Unsupported
                // rather than claiming an immediate multicast was sent; raw backend
                // performs an actual reannounce.
                let outcome = entry.reannounce();
                if outcome == catplay_bonjour::ReannounceOutcome::Unsupported {
                    debug!("Bonjour reannounce unsupported by backend; relying on daemon refresh/TTL");
                } else if outcome == catplay_bonjour::ReannounceOutcome::NotActive {
                    debug!("Bonjour reannounce skipped: registration not active");
                }

                let client = CarPlayCtrlClient::new(&phone.1.entry);
                let hostname = &phone.1.entry.meta.hostname;

                // The Bonjour ID is a routing hint, not authenticated identity.
                for i in 0..MAX_ATTEMPTS {
                    debug!("Inviting client(attempt {}/{}): {:?}", i + 1, MAX_ATTEMPTS, hostname);
                    select! {
                        biased;
                        changed = recv.changed() => {
                            if changed.is_err() { return; }
                            continue 'discover;
                        }
                        result = client.connect(&mac_addr, TIMEOUT) => {
                            match result {
                                Ok(_) => { debug!("Invite accepted by {}", hostname); break },
                                Err(err) => {
                                    debug!("Invite rejected by {}: {err:?}", hostname)
                                }
                            }
                        }

                    }
                }
            }

            select! {
                _ = sleep(RETRY_DELAY) => {}
                changed = recv.changed() => {
                    if changed.is_err() { return; }
                }
            }
        }
    }
}

impl Drop for CarPlayInviter {
    fn drop(&mut self) {
        debug!("Dropped CarPlayInviter!");
    }
}

// Unpinned discovery prefers the listed order, then any phone. Never fall back to another peer
// for a pinned receiver. Multiple entries claiming the same ID are ambiguous.
fn select_peer<'a, T: 'a>(
    entries: impl Iterator<Item = T>,
    target: Option<MacAddr6>,
    priority: &[MacAddr6],
    id: impl Fn(&T) -> &'a str,
) -> Option<T> {
    let Some(target) = target else {
        let rank = |entry: &T| {
            let mac = id(entry).parse::<MacAddr6>().ok();
            priority.iter().position(|p| Some(*p) == mac).unwrap_or(priority.len())
        };
        return entries.min_by_key(rank);
    };
    let mut matches = entries.filter(|entry| id(entry).parse::<MacAddr6>().ok() == Some(target));
    let first = matches.next()?;
    if matches.next().is_some() { return None; }
    Some(first)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn advertisement_is_evidence_only_and_detects_duplicate_claims() {
        let peer: MacAddr6 = "02:11:22:33:44:55".parse().unwrap();
        let status = |ids: &[&str]| advertisement_status(ids.iter().copied(), peer);
        assert_eq!(status(&[]), PhoneAdvertisement::NotObserved);
        assert_eq!(status(&["invalid", "02:11:22:33:44:66"]), PhoneAdvertisement::NotObserved);
        assert_eq!(status(&["02:11:22:33:44:66", "02:11:22:33:44:55"]), PhoneAdvertisement::Advertised);
        assert_eq!(status(&["02:11:22:33:44:55", "02:11:22:33:44:55"]), PhoneAdvertisement::Ambiguous);
    }

    #[test]
    fn selected_peer_never_falls_back_or_accepts_ambiguous_id() {
        let target: MacAddr6 = "02:11:22:33:44:55".parse().unwrap();
        let choose = |entries: &[&'static str], target| select_peer(entries.iter().copied(), target, &[], |id| *id);
        assert_eq!(choose(&["02:11:22:33:44:66","02:11:22:33:44:55"], Some(target)), Some("02:11:22:33:44:55"));
        assert_eq!(choose(&["invalid","02:11:22:33:44:66"], Some(target)), None);
        assert_eq!(choose(&["02:11:22:33:44:55","02:11:22:33:44:55"], Some(target)), None);
        assert_eq!(choose(&["02:11:22:33:44:66","02:11:22:33:44:55"], None), Some("02:11:22:33:44:66"));
        assert_eq!(choose(&[], Some(target)), None);
    }

    #[test]
    fn unpinned_selection_follows_priority_then_discovery_order() {
        let first: MacAddr6 = "02:11:22:33:44:01".parse().unwrap();
        let second: MacAddr6 = "02:11:22:33:44:02".parse().unwrap();
        let choose = |entries: &[&'static str]| select_peer(entries.iter().copied(), None, &[first, second], |id| *id);
        assert_eq!(choose(&["02:11:22:33:44:03", "02:11:22:33:44:02", "02:11:22:33:44:01"]), Some("02:11:22:33:44:01"));
        assert_eq!(choose(&["02:11:22:33:44:03", "02:11:22:33:44:02"]), Some("02:11:22:33:44:02"));
        assert_eq!(choose(&["invalid", "02:11:22:33:44:03"]), Some("invalid"));
        assert_eq!(choose(&[]), None);
    }
}
