//! Data and hand-off between the native phone picker (car screen) and the
//! phone control runner, which owns the receiver.
//!
//! The picker never touches the receiver. It reads the latest [`Snapshot`] and
//! leaves at most one [`PhoneAction`] for the runner. The runner revalidates the
//! action against a fresh listing before doing anything, so a screen that was
//! drawn from an older list cannot act on it.
//!
//! Phone names and Bluetooth addresses are private. Nothing in this module
//! prints them: every `Debug` impl shows only counts and flags.

use std::{
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
    time::{Duration, Instant},
};

use macaddr::MacAddr6;

/// Longest phone or Bluetooth name kept, in characters.
pub const MAX_NAME_CHARS: usize = 24;
/// Most phones offered; matches the priority list plus some unlisted bonds.
pub const MAX_PHONES: usize = 32;

/// Bounded, printable text from a remote device, or `None` when nothing is left.
pub fn sanitize_name(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_NAME_CHARS * 2)
        .collect();
    let trimmed: String = cleaned.trim().chars().take(MAX_NAME_CHARS).collect();
    let trimmed = trimmed.trim_end().to_owned();
    (!trimmed.is_empty()).then_some(trimmed)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PhoneId(pub MacAddr6);

impl std::fmt::Debug for PhoneId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PhoneId(..)")
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct PhoneEntry {
    pub id: PhoneId,
    /// `None` when the backend cannot tell the phone's name.
    pub name: Option<String>,
    pub connected: bool,
}

impl std::fmt::Debug for PhoneEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PhoneEntry").field("connected", &self.connected).finish_non_exhaustive()
    }
}

/// Why the last picker action did not do what was asked. Shown for a few seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    SwitchFailed,
    ActionFailed,
    /// The list changed under the screen, so the action was dropped.
    Stale,
    /// An earlier action was still waiting, so this one was dropped.
    Busy,
}

impl Notice {
    pub const fn label(self) -> &'static str {
        match self {
            Self::SwitchFailed => "Switch failed. Try again",
            Self::ActionFailed => "That did not work",
            Self::Stale => "Phone list changed. Try again",
            Self::Busy => "Still working. Try again",
        }
    }
}

/// Everything the picker displays. Two lists that are equal draw equal screens.
#[derive(Clone, PartialEq, Eq)]
pub struct PhoneList {
    /// Priority order first, then bonded phones that are not in the priority list.
    pub entries: Vec<PhoneEntry>,
    /// What this car advertises over Bluetooth; what a new phone looks for.
    pub bt_name: String,
    /// A deliberate disconnect is holding connections off.
    pub held: bool,
    /// The listed phone the receiver is using now: the last phone to link,
    /// confirmed by a running session or a live Bluetooth link. A phone that
    /// merely linked earlier is not active.
    pub active: Option<PhoneId>,
    /// The target of a switch in progress.
    pub switching: Option<PhoneId>,
    pub notice: Option<Notice>,
    /// The bond list could not be read (kernel controller or BlueZ down). Then
    /// `entries` is empty: a saved priority list may name phones that are no
    /// longer paired, so it is never offered in their place.
    pub bonds_unavailable: bool,
    /// The receiver has a session or a confirmed phone link. Lets a disconnect
    /// be offered even when that phone cannot be listed.
    pub linked: bool,
}

impl std::fmt::Debug for PhoneList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PhoneList")
            .field("phones", &self.entries.len())
            .field("held", &self.held)
            .field("bonds_unavailable", &self.bonds_unavailable)
            .field("linked", &self.linked)
            .field("switching", &self.switching.is_some())
            .field("notice", &self.notice)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Snapshot {
    /// Changes whenever the list changes. An action is only valid for the
    /// generation it was chosen on.
    pub generation: u64,
    pub list: PhoneList,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionKind {
    /// Move to this phone once. The configured priority order is kept.
    Switch,
    Resume,
    Disconnect,
    Forget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhoneAction {
    pub generation: u64,
    /// The listed phone acted on. `None` only for a resume or disconnect of
    /// whatever the receiver is doing, offered when no list can be shown.
    pub id: Option<PhoneId>,
    pub kind: ActionKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitError {
    /// An earlier action has not been taken by the runner yet.
    Busy,
    /// The list moved on since the action was chosen.
    Stale,
    NoList,
}

#[derive(Default)]
struct Inner {
    snapshot: Option<Snapshot>,
    pending: Option<PhoneAction>,
    wanted_at: Option<Instant>,
    /// Why the last submit was refused, until the runner reports it.
    rejected: Option<SubmitError>,
}

/// One per process in production (see [`PhoneBridge::shared`]); tests make their own.
#[derive(Default)]
pub struct PhoneBridge {
    inner: Mutex<Inner>,
}

impl PhoneBridge {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn shared() -> Arc<Self> {
        static SHARED: OnceLock<Arc<PhoneBridge>> = OnceLock::new();
        SHARED.get_or_init(Self::new).clone()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Stores the list, bumping the generation only when it differs.
    pub fn publish(&self, list: PhoneList) -> u64 {
        let mut inner = self.lock();
        let generation = match inner.snapshot.as_ref() {
            Some(old) if old.list == list => return old.generation,
            Some(old) => old.generation.wrapping_add(1),
            None => 1,
        };
        inner.snapshot = Some(Snapshot { generation, list });
        generation
    }

    pub fn snapshot(&self) -> Option<Snapshot> {
        self.lock().snapshot.clone()
    }

    pub fn generation(&self) -> Option<u64> {
        self.lock().snapshot.as_ref().map(|s| s.generation)
    }

    /// The picker is on screen or reachable, so the runner should keep the list fresh.
    pub fn want(&self) {
        self.lock().wanted_at = Some(Instant::now());
    }

    pub fn wanted_within(&self, window: Duration) -> bool {
        self.lock().wanted_at.is_some_and(|at| at.elapsed() <= window)
    }

    /// Queues `action` for the runner. A refusal is also kept for the runner,
    /// which tells the driver, so no press is dropped silently.
    pub fn submit(&self, action: PhoneAction) -> Result<(), SubmitError> {
        let mut inner = self.lock();
        let result = match inner.snapshot.as_ref() {
            None => Err(SubmitError::NoList),
            Some(snapshot) if snapshot.generation != action.generation => Err(SubmitError::Stale),
            Some(_) if inner.pending.is_some() => Err(SubmitError::Busy),
            Some(_) => Ok(()),
        };
        match result {
            Ok(()) => inner.pending = Some(action),
            // Without a list there is nothing to show the notice on.
            Err(SubmitError::NoList) => {}
            Err(err) => inner.rejected = Some(err),
        }
        result
    }

    /// The refusal of the last rejected submit, at most once.
    pub fn take_rejection(&self) -> Option<SubmitError> {
        self.lock().rejected.take()
    }

    /// Takes the waiting action, at most once.
    pub fn take_action(&self) -> Option<PhoneAction> {
        self.lock().pending.take()
    }
}

#[cfg(test)]
pub(crate) fn sample_mac(last: u8) -> MacAddr6 {
    MacAddr6::new(2, 0x11, 0x22, 0x33, 0x44, last)
}

#[cfg(test)]
pub(crate) fn sample_list(n: u8) -> PhoneList {
    PhoneList {
        entries: (1..=n)
            .map(|i| PhoneEntry {
                id: PhoneId(sample_mac(i)),
                name: Some(format!("Phone {i}")),
                connected: false,
            })
            .collect(),
        bt_name: "CatPlay".into(),
        held: false,
        active: None,
        switching: None,
        notice: None,
        bonds_unavailable: false,
        linked: false,
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    use super::sample_list as list;
    use super::sample_mac as mac;

    #[test]
    fn names_are_bounded_and_printable() {
        assert_eq!(sanitize_name("  Ana\u{7}'s\nphone  ").as_deref(), Some("Ana 's phone"));
        assert_eq!(sanitize_name("\u{0}\u{1} "), None);
        assert_eq!(sanitize_name(&"x".repeat(200)).unwrap().chars().count(), MAX_NAME_CHARS);
    }

    #[test]
    fn debug_output_never_contains_names_or_addresses() {
        let mut l = list(2);
        l.entries[0].name = Some("SecretName".into());
        let text = format!("{l:?} {:?} {:?}", l.entries[0], Snapshot { generation: 3, list: l.clone() });
        assert!(!text.contains("SecretName"));
        assert!(!text.to_lowercase().contains("22:33"));
        assert!(!text.contains("CatPlay"));
        let action = PhoneAction {
            generation: 1,
            id: Some(l.entries[0].id),
            kind: ActionKind::Forget,
        };
        assert!(!format!("{action:?}").to_lowercase().contains("22:33"));
    }

    #[test]
    fn generation_changes_only_with_the_content() {
        let bridge = PhoneBridge::new();
        assert_eq!(bridge.publish(list(2)), 1);
        assert_eq!(bridge.publish(list(2)), 1);
        assert_eq!(bridge.publish(list(3)), 2);
        let mut flipped = list(3);
        flipped.entries[1].connected = true;
        assert_eq!(bridge.publish(flipped), 3);
    }

    #[test]
    fn one_action_at_a_time_and_only_for_the_current_generation() {
        let bridge = PhoneBridge::new();
        let id = Some(PhoneId(mac(1)));
        let action = |generation| PhoneAction {
            generation,
            id,
            kind: ActionKind::Switch,
        };
        assert_eq!(bridge.submit(action(1)), Err(SubmitError::NoList));
        bridge.publish(list(2));
        assert_eq!(bridge.submit(action(9)), Err(SubmitError::Stale));
        assert_eq!(bridge.submit(action(1)), Ok(()));
        assert_eq!(bridge.submit(action(1)), Err(SubmitError::Busy));
        assert_eq!(bridge.take_action(), Some(action(1)));
        assert_eq!(bridge.take_action(), None);
        bridge.publish(list(3));
        assert_eq!(bridge.submit(action(1)), Err(SubmitError::Stale));
    }

    #[test]
    fn a_refused_submit_is_kept_for_the_runner_to_report() {
        let bridge = PhoneBridge::new();
        let action = |generation| PhoneAction {
            generation,
            id: Some(PhoneId(mac(1))),
            kind: ActionKind::Switch,
        };
        assert_eq!(bridge.submit(action(1)), Err(SubmitError::NoList));
        assert_eq!(bridge.take_rejection(), None);
        bridge.publish(list(2));
        assert_eq!(bridge.submit(action(1)), Ok(()));
        assert_eq!(bridge.take_rejection(), None);
        assert_eq!(bridge.submit(action(1)), Err(SubmitError::Busy));
        assert_eq!(bridge.take_rejection(), Some(SubmitError::Busy));
        assert_eq!(bridge.take_rejection(), None);
        assert_eq!(bridge.submit(action(7)), Err(SubmitError::Stale));
        assert_eq!(bridge.take_rejection(), Some(SubmitError::Stale));
    }
}
