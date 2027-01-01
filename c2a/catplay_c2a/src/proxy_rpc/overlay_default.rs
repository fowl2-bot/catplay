use crate::{
    proxy_rpc::{OverlayPeerState, OverlayPolicy},
    ui::UiState,
};
use catplay_bt::{BluetoothBackend, BluezManager, configured_backend, kernel_owner};
use catplay_util::{EventReconciler, EventSleeper, EventToken, LazyAsync, deadline_after, event_select};
use log::{debug, warn};
use std::time::Duration;

pub struct OverlayPolicyDefault {
    hci: String,
    bluez: Option<LazyAsync<BluezManager>>,
    kernel: bool,
    peer: OverlayPeerState,
    overlay: Option<UiState>,
}

impl OverlayPolicyDefault {
    pub fn new(hci: &str) -> Self {
        let hci = hci.to_owned();
        let backend = configured_backend();
        let kernel = matches!(backend, Ok(BluetoothBackend::Kernel));
        let bluez = matches!(backend, Ok(BluetoothBackend::Bluez))
            .then(|| LazyAsync::new({ let hci = hci.clone(); move || Self::start_pin_agent(hci) }));
        Self {
            hci,
            bluez,
            kernel,
            peer: OverlayPeerState::Unconnected,
            overlay: None,
        }
    }
    pub fn pairing_agent_available(&self) -> Option<bool> {
        if self.kernel {
            return Some(kernel_owner(&self.hci).is_some());
        }
        self.bluez.as_ref()?.as_ref().as_ref().map(|mgr| mgr.is_pin_agent_active())
    }

    pub fn pending_pairing(&self) -> Option<catplay_bt::PairingRequest> {
        if self.peer != OverlayPeerState::Unconnected {
            return None;
        }
        if self.kernel {
            return kernel_owner(&self.hci)?.pending_pairing().filter(|req| req.hci == self.hci);
        }
        let mgr = self.bluez.as_ref()?.as_ref().as_ref()?;
        if !mgr.is_pin_agent_active() {
            return None;
        }
        mgr.get_pairing_request().filter(|req| req.hci == self.hci)
    }

    pub fn resolve_pairing(&self, expected: &catplay_bt::PairingRequest, accept: bool) -> bool {
        if self.peer != OverlayPeerState::Unconnected || expected.hci != self.hci {
            return false;
        }
        // A code the car cannot show truthfully can only be rejected, never accepted.
        if accept && !pairing_code_valid(expected) {
            warn!("Rejecting pairing request with an out-of-range code");
            self.resolve_pairing(expected, false);
            return false;
        }
        if self.kernel {
            return kernel_owner(&self.hci).is_some_and(|mgr| mgr.resolve_pairing(expected, accept));
        }
        self.bluez.as_ref().and_then(|b| b.as_ref().as_ref())
            .is_some_and(|mgr| mgr.resolve_pairing_request(expected, accept))
    }

    /// None for legacy BlueZ; Some(open) when the kernel owner is available.
    pub fn kernel_pairing_window(&self) -> Option<bool> {
        if !self.kernel || self.peer != OverlayPeerState::Unconnected { return None; }
        kernel_owner(&self.hci).map(|owner| owner.pairing_open())
    }

    pub fn open_kernel_pairing(&self) {
        if self.peer != OverlayPeerState::Unconnected || !self.kernel { return; }
        if let Some(owner) = kernel_owner(&self.hci) {
            if let Err(error) = owner.try_open_pairing() {
                warn!("Could not open kernel Bluetooth pairing window: {error}");
            }
        }
    }

    async fn start_pin_agent(hci: String) -> BluezManager {
        loop {
            let mut mgr = BluezManager::new();
            match mgr.register_pin_agent().await {
                Ok(()) => {
                    if let Err(err) = mgr.set_discoverable(&hci, true).await {
                        warn!("Failed to set BlueZ adapter discoverable: {err}");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                    if let Err(err) = mgr.set_pairable(&hci, true).await {
                        warn!("Failed to set BlueZ adapter pairable: {err}");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                    return mgr;
                }
                Err(err) => {
                    debug!("BlueZ agent not available: {err}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }
}

/// Just Works, or a numeric comparison code that fits six digits. Anything else
/// is never displayed (no wrapping) and never accepted.
pub(crate) fn pairing_code_valid(req: &catplay_bt::PairingRequest) -> bool {
    code_in_range(req.is_just_works(), req.passkey)
}

fn code_in_range(just_works: bool, passkey: u32) -> bool {
    just_works || passkey <= 999_999
}

impl OverlayPolicy for OverlayPolicyDefault {
    fn overlay(&mut self) -> Option<UiState> {
        if self.peer != OverlayPeerState::Unconnected {
            return None;
        }

        if let Some(req) = self.pending_pairing().filter(pairing_code_valid)
        {
            let is_just_works = req.is_just_works();
            let device = req.remote_name.unwrap_or_else(|| if self.kernel { req.remote_mac.clone() } else { "unknown".into() });
            if is_just_works {
                return Some(UiState::Pairing {
                    device,
                    pin: "JUST WORKS (no MITM)".into(),
                    car_confirms: !self.kernel,
                });
            }
            return Some(UiState::Pairing {
                device,
                pin: format!("{:06}", req.passkey),
                car_confirms: !self.kernel,
            });
        }

        // return Some(UiState::Connecting {
        //     device: "iPhone".into(),
        //     ticks: 10,
        // });

        Some(UiState::WaitingForConnection)
    }

    fn on_hid_interact(&mut self) -> bool {
        // Kernel pairing is deliberately never confirmed by the legacy
        // any-HID interaction path. Only native dashboard confirmation counts.
        if self.kernel { return true; }
        if let Some(req) = self.pending_pairing()
        {
            // Legacy BlueZ: any key accepts, but only a request whose code was shown.
            if pairing_code_valid(&req) { req.accept() } else { req.reject() }
            return false;
        }

        true
    }

    fn set_peer_state(&mut self, state: OverlayPeerState) {
        self.peer = state;
    }
}

impl EventReconciler for OverlayPolicyDefault {
    type Error = ();

    async fn reconcile(&mut self) -> Result<(), Self::Error> {
        // A resolved LazyAsync never recreates its manager unless reset.
        if let Some(bluez) = self.bluez.as_mut() {
            if bluez.as_ref().as_ref().is_some_and(|mgr| !mgr.is_pin_agent_active()) {
                warn!("BlueZ pairing agent was lost; re-registering");
                let hci = self.hci.clone();
                bluez.reset(move || Self::start_pin_agent(hci));
            }
        }
        self.overlay = self.overlay();
        Ok(())
    }
}

impl EventSleeper for OverlayPolicyDefault {
    async fn sleep(&mut self) -> Option<EventToken> {
        if let Some(mut bluez) = self.bluez.as_mut() {
            event_select!(bluez, deadline_after(Duration::from_secs(1)))
        } else {
            event_select!(deadline_after(Duration::from_secs(1)))
        }
    }
}

#[cfg(test)]
mod code_range_tests {
    use super::code_in_range;

    #[test]
    fn only_six_digit_codes_or_just_works_are_valid() {
        assert!(code_in_range(false, 0));
        assert!(code_in_range(false, 999_999));
        assert!(!code_in_range(false, 1_000_000));
        assert!(!code_in_range(false, u32::MAX));
        assert!(code_in_range(true, u32::MAX));
    }
}
