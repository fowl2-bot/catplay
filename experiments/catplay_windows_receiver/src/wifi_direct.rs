//! Experimental opt-in Wi-Fi Direct GO transport. No radio actions in tests.
//! The publisher has no public pre-peer interface GUID. Require a sole newly
//! operational Microsoft virtual adapter, optionally an exact operator selector,
//! and pin its identity/address set for the lifetime of the transport.
use std::net::SocketAddr;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Candidate {
    id: String,
    name: String,
    up: bool,
    addresses: Option<Vec<SocketAddr>>,
}

fn no_active_go(candidates: &[Candidate]) -> Result<(), String> {
    if candidates.iter().any(|c| c.up) {
        return Err("A Wi-Fi Direct virtual interface is already up; stop existing GO/hotspot first".into());
    }
    Ok(())
}

fn is_auto_selector(selector: &str) -> bool {
    selector.eq_ignore_ascii_case("auto")
}

/// WPA2 personal passphrase shape shared by setup and the receiver child.
/// An empty value is rejected here; setup treats a blank field separately as
/// "generate or reuse the passphrase in private receiver state".
pub(crate) fn valid_wpa_passphrase(passphrase: &str) -> bool {
    (8..=63).contains(&passphrase.len())
        && passphrase.bytes().all(|b| (32..=126).contains(&b))
}

/// An explicit selector matches by adapter GUID (case-insensitive, braces
/// optional) or by exact virtual-adapter name. This is the same rule the
/// runtime selection uses after the publisher starts, so preflight
/// validation cannot accept a selector the runtime would reject.
fn selector_matches(selector: &str, candidate: &Candidate) -> bool {
    selector.trim_matches(['{', '}']).eq_ignore_ascii_case(candidate.id.trim_matches(['{', '}']))
        || selector == candidate.name
}

/// Non-invasive preflight decision over an already-enumerated adapter
/// inventory. Never creates or starts a publisher and never activates a
/// radio; callers only read the inventory. `auto` always passes the
/// selector check (a driver may only enumerate its virtual adapter once
/// the publisher starts, and runtime selection then fails closed), while
/// an explicit selector must match exactly one enumerated virtual adapter
/// before Start so a typo fails in readiness instead of after a 20s
/// publisher-start timeout.
fn validate_preflight_selector(selector: &str, candidates: &[Candidate]) -> Result<(), String> {
    if selector.trim().is_empty() {
        return Err("Select auto or an explicit Wi-Fi Direct adapter".into());
    }
    no_active_go(candidates)?;
    if is_auto_selector(selector) {
        return Ok(());
    }
    let mut matches = candidates.iter().filter(|c| selector_matches(selector, c));
    match (matches.next(), matches.next()) {
        (Some(_), None) => Ok(()),
        (Some(_), Some(_)) => Err(format!(
            "Wi-Fi Direct adapter selector '{selector}' matches multiple enumerated virtual adapters; use auto or a specific adapter GUID"
        )),
        (None, _) => Err(format!(
            "Wi-Fi Direct adapter selector '{selector}' does not match any enumerated Wi-Fi Direct virtual adapter; use auto or the exact virtual adapter name/GUID"
        )),
    }
}

fn select_ready(candidates: &[Candidate], selector: &str) -> Result<Option<Candidate>, String> {
    let mut active = candidates.iter().filter(|c| c.up);
    let Some(c) = active.next() else { return Ok(None); };
    if active.next().is_some() {
        return Err("Multiple active Wi-Fi Direct virtual interfaces; refusing ambiguous AP binding".into());
    }
    if !is_auto_selector(selector) && !selector_matches(selector, c) {
        return Err("The active Wi-Fi Direct virtual interface does not match IFACE".into());
    }
    if c.addresses.as_ref().is_none_or(|a| a.is_empty()) { return Ok(None); }
    Ok(Some(c.clone()))
}

// Stable, credential-free diagnostic format and error aggregation are testable
// without WinRT or radio access.
#[cfg(any(windows, test))]
fn native_diagnostic(stage: &str, code: u32) -> String {
    format!("WIFI_DIRECT_ERROR stage={stage} HRESULT=0x{code:08X}")
}

#[cfg(any(windows, test))]
fn combine_errors(first: Result<(), String>, second: Result<(), String>) -> Result<(), String> {
    match (first, second) {
        (Ok(()), result) | (result, Ok(())) => result,
        (Err(first), Err(second)) => Err(format!("{first}; {second}")),
    }
}

#[cfg(windows)]
mod native {
    use super::*;
    use std::{
        sync::{Arc, atomic::{AtomicBool, Ordering}, mpsc},
        time::{Duration, Instant},
    };
    use catplay_wifi_direct::{LegacyApConfig, LifecycleState, WindowsLegacyApLifecycle};
    use windows::{
        core::{HSTRING, Interface, RuntimeType},
        Devices::Enumeration::DeviceInformation,
        Devices::WiFiDirect::{
            WiFiDirectConnectionListener, WiFiDirectConnectionRequest,
            WiFiDirectConnectionRequestedEventArgs, WiFiDirectConnectionStatus, WiFiDirectDevice,
        },
        Foundation::{AsyncStatus, EventRegistrationToken, IAsyncOperation, IPropertyValue, TypedEventHandler, Collections::IIterable},
        Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED},
    };

    // Stable stage + HRESULT, without arbitrary WinRT error strings that could
    // include network names or credentials. Keep detailed native codes usable.
    fn winrt_failure(stage: &str, error: windows::core::Error) -> String {
        native_diagnostic(stage, error.code().0 as u32)
    }

    fn lifecycle_failure(error: &catplay_wifi_direct::LifecycleError) -> String {
        let hr = error.hresult.map(|code| format!(" HRESULT=0x{code:08X}")).unwrap_or_default();
        // The status callback supplies a numeric WiFiDirectError, not a secret.
        let status = error.message.strip_prefix("WiFiDirectError code ")
            .and_then(|raw| raw.parse::<i32>().ok())
            .map(|code| format!(" wifi_direct_error={code}")).unwrap_or_default();
        format!("WIFI_DIRECT_ERROR stage={} kind={}{hr}{status}", error.stage, error.kind.as_str())
    }

    fn publisher_failure(context: &str, snapshot: &catplay_wifi_direct::LifecycleSnapshot) -> String {
        let cause = snapshot.last_error.as_ref().map(lifecycle_failure).unwrap_or_default();
        format!("WIFI_DIRECT_ERROR stage={context} state={:?} publisher_status={:?} {cause}; check Wi-Fi adapter/driver and Mobile Hotspot", snapshot.state, snapshot.status)
    }

    fn inventory() -> Result<Vec<Candidate>, String> {
        catplay_netif::wifi_direct_adapters().map(|entries| entries.into_iter().map(|a| Candidate {
            id: a.id, name: a.name, up: a.up, addresses: a.addresses,
        }).collect()).map_err(|e| format!("Wi-Fi Direct adapter inventory failed: {e}"))
    }

    struct Apartment;
    impl Apartment {
        fn new() -> Result<Self, String> {
            unsafe { RoInitialize(RO_INIT_MULTITHREADED) }
                .map_err(|e| winrt_failure("initialize_winrt", e))?;
            Ok(Self)
        }
    }
    impl Drop for Apartment {
        fn drop(&mut self) { unsafe { RoUninitialize(); } }
    }

    // A request must be closed even on queue overflow, cancellation, or rejection.
    struct Request(WiFiDirectConnectionRequest);
    impl Drop for Request {
        fn drop(&mut self) {
            if let Err(e) = self.0.Close() {
                eprintln!("WIFI_DIRECT_CLEANUP=uncertain: {}", winrt_failure("cleanup_close_request", e));
            }
        }
    }

    struct Operation<T: RuntimeType + 'static> {
        op: IAsyncOperation<T>,
        deadline: Instant,
    }
    impl<T: RuntimeType + 'static> Drop for Operation<T> {
        fn drop(&mut self) {
            match self.op.Status() {
                Ok(s) if s == AsyncStatus::Started => {
                    if let Err(e) = self.op.Cancel() {
                        eprintln!("WIFI_DIRECT_CLEANUP=uncertain: {}", winrt_failure("cleanup_cancel_operation", e));
                    }
                }
                Err(e) => eprintln!("WIFI_DIRECT_CLEANUP=uncertain: {}", winrt_failure("cleanup_operation_status", e)),
                _ => {}
            }
            if let Err(e) = self.op.Close() {
                eprintln!("WIFI_DIRECT_CLEANUP=uncertain: {}", winrt_failure("cleanup_close_operation", e));
            }
        }
    }

    struct Pending {
        operation: Operation<WiFiDirectDevice>,
        _request: Request,
    }
    struct Verifying {
        operation: Operation<DeviceInformation>,
        request: Request,
        id: HSTRING,
    }

    const LEGACY_PROPERTY: &str = "System.Devices.WiFiDirect.IsLegacyDevice";

    fn legacy_flag(info: &DeviceInformation) -> Option<bool> {
        info.Properties().and_then(|props| props.Lookup(&HSTRING::from(LEGACY_PROPERTY)))
            .and_then(|value| value.cast::<IPropertyValue>()).and_then(|value| value.GetBoolean()).ok()
    }

    struct Peer(WiFiDirectDevice);
    impl Drop for Peer {
        fn drop(&mut self) {
            if let Err(e) = self.0.Close() { eprintln!("WIFI_DIRECT_CLEANUP=uncertain: {}", winrt_failure("cleanup_close_peer", e)); }
        }
    }

    struct Peers {
        listener: WiFiDirectConnectionListener,
        token: Option<EventRegistrationToken>,
        rx: mpsc::Receiver<Request>,
        accepting: Arc<AtomicBool>,
        verifying: Option<Verifying>,
        pending: Option<Pending>,
        peer: Option<Peer>,
        peer_deadline: Option<Instant>,
        peer_correlated: bool,
    }

    impl Peers {
        fn new() -> Result<Self, String> {
            let listener = WiFiDirectConnectionListener::new().map_err(|e| winrt_failure("create_listener", e))?;
            let (tx, rx) = mpsc::sync_channel::<Request>(1);
            let accepting = Arc::new(AtomicBool::new(true));
            let enabled = accepting.clone();
            let handler = TypedEventHandler::<WiFiDirectConnectionListener, WiFiDirectConnectionRequestedEventArgs>::new(
                move |_, args| {
                    if let Some(args) = args.as_ref() {
                        if let Ok(request) = args.GetConnectionRequest() {
                            let request = Request(request);
                            if enabled.load(Ordering::Acquire) {
                                // No waiting or device negotiation in the WinRT event callback.
                                let _ = tx.try_send(request);
                            }
                        }
                    }
                    Ok(())
                }
            );
            let token = listener.ConnectionRequested(&handler).map_err(|e| winrt_failure("register_listener", e))?;
            Ok(Self { listener, token: Some(token), rx, accepting, verifying: None, pending: None, peer: None, peer_deadline: None, peer_correlated: false })
        }

        fn begin_connection(&mut self, request: Request, id: &HSTRING) {
            match WiFiDirectDevice::FromIdAsync(id) {
                Ok(op) => self.pending = Some(Pending {
                    operation: Operation { op, deadline: Instant::now() + Duration::from_secs(15) },
                    _request: request,
                }),
                Err(e) => eprintln!("{}", winrt_failure("peer_connection_start", e)),
            }
        }

        fn poll(&mut self, selected: Option<&Candidate>) -> Result<(), String> {
            if let Some(peer) = self.peer.as_ref() {
                match peer.0.ConnectionStatus() {
                    Ok(s) if s == WiFiDirectConnectionStatus::Connected => {
                        // Once Windows supplies the legacy peer endpoint, require its
                        // local IP to belong to the already selected virtual interface.
                        if let Some(selected) = selected {
                            if !self.peer_correlated && self.peer_deadline.is_none() {
                                self.peer_deadline = Some(Instant::now() + Duration::from_secs(10));
                            }
                            let expected = selected.addresses.as_deref().unwrap_or_default();
                            let pairs = peer.0.GetConnectionEndpointPairs()
                                .map_err(|e| winrt_failure("peer_endpoint_query", e))?;
                            let mut matched = false;
                            for pair in pairs {
                                let Ok(host) = pair.LocalHostName() else { continue; };
                                let Ok(raw) = host.RawName() else { continue; };
                                let raw = raw.to_string();
                                let Ok(ip) = raw.split('%').next().unwrap_or("").parse::<std::net::IpAddr>() else { continue; };
                                let reported_id = host.IPInformation().and_then(|info| info.NetworkAdapter())
                                    .and_then(|adapter| adapter.NetworkAdapterId()).ok()
                                    .map(|id| format!("{id:?}"));
                                let same_id = |id: &str| id.trim_matches(['{', '}']).eq_ignore_ascii_case(selected.id.trim_matches(['{', '}']));
                                if reported_id.as_ref().is_some_and(|id| !same_id(id)) {
                                    continue; // Other endpoint pairs may refer to unrelated interfaces.
                                }
                                if !expected.iter().any(|a| a.ip() == ip) { continue; }
                                if reported_id.as_ref().is_some_and(|id| same_id(id)) {
                                    matched = true;
                                } else if let std::net::IpAddr::V4(ip) = ip {
                                    // Some WinRT HostName objects omit IPInformation.
                                    // Only use IPv4 fallback when no other native
                                    // interface owns the same address.
                                    matched |= catplay_netif::uniquely_owns_ipv4(&selected.id, ip)
                                        .map_err(|e| format!("WIFI_DIRECT_ERROR stage=peer_ipv4_ownership: {e}"))?;
                                }
                                // Never match unscoped IPv6 solely by address.

                            }
                            if !matched {
                                if self.peer_deadline.is_some_and(|at| Instant::now() < at) {
                                    // Allow endpoint assignment to settle, but never silently
                                    // accept a permanent mismatch.
                                } else {
                                    return Err("Wi-Fi Direct peer endpoint did not correlate with selected AP interface".into());
                                }
                            } else {
                                self.peer_deadline = None;
                                if !self.peer_correlated {
                                    self.peer_correlated = true;
                                    eprintln!("WIFI_DIRECT_PEER=endpoint_correlated");
                                }
                            }
                        }
                    }
                    Ok(_) => { self.peer = None; self.peer_deadline = None; self.peer_correlated = false; }
                    Err(e) => return Err(winrt_failure("peer_status", e)),
                }
            }
            if let Some(verifying) = self.verifying.as_ref() {
                match verifying.operation.op.Status() {
                    Ok(s) if s == AsyncStatus::Started && Instant::now() < verifying.operation.deadline => {}
                    Ok(s) if s == AsyncStatus::Completed => {
                        let verifying = self.verifying.take().unwrap();
                        match verifying.operation.op.GetResults() {
                            Ok(info) if info.Id().ok().as_ref() == Some(&verifying.id) && legacy_flag(&info) == Some(true) => {
                                self.begin_connection(verifying.request, &verifying.id);
                            }
                            _ => eprintln!("WIFI_DIRECT_PEER=rejected_not_verified_legacy"),
                        }
                    }
                    Ok(s) if s == AsyncStatus::Started => return Err("Wi-Fi Direct legacy property verification timed out".into()),
                    Ok(_) => { self.verifying = None; eprintln!("WIFI_DIRECT_PEER=rejected_not_verified_legacy"); }
                    Err(e) => return Err(winrt_failure("legacy_property_status", e)),
                }
            }
            if let Some(pending) = self.pending.as_ref() {
                match pending.operation.op.Status() {
                    Ok(s) if s == AsyncStatus::Started && Instant::now() < pending.operation.deadline => {}
                    Ok(s) if s == AsyncStatus::Completed => {
                        let pending = self.pending.take().unwrap();
                        match pending.operation.op.GetResults() {
                            Ok(device) => {
                                self.peer = Some(Peer(device));
                                self.peer_deadline = None;
                                self.peer_correlated = false;
                                eprintln!("WIFI_DIRECT_PEER=device_obtained");
                            }
                            Err(e) => eprintln!("{}", winrt_failure("association_result", e)),
                        }
                    }
                    // Do not start a replacement operation while cancellation
                    // of the old WinRT association could still be outstanding.
                    Ok(s) if s == AsyncStatus::Started => return Err("Wi-Fi Direct association timed out".into()),
                    Ok(status) => {
                        if let Ok(code) = pending.operation.op.ErrorCode() {
                            eprintln!("WIFI_DIRECT_ERROR stage=association status={status:?} HRESULT=0x{:08X}", code.0 as u32);
                        } else {
                            eprintln!("WIFI_DIRECT_ERROR stage=association status={status:?}");
                        }
                        self.pending = None;
                    }
                    Err(e) => return Err(winrt_failure("association_status", e)),

                }
            }
            if let Ok(request) = self.rx.try_recv() {
                if self.verifying.is_some() || self.pending.is_some() || self.peer.is_some() {
                    return Ok(()); // bounded single peer; request RAII rejects extra
                }
                let info = match request.0.DeviceInformation() {
                    Ok(info) => info,
                    Err(e) => { eprintln!("{}", winrt_failure("peer_device_info", e)); return Ok(()); }
                };
                // Do not auto-pair arbitrary native Wi-Fi Direct devices. Legacy
                // clients must already know the AP WPA passphrase. If the OS does
                // not expose this documented property, fail closed.
                let id = match info.Id() {
                    Ok(id) => id,
                    Err(e) => { eprintln!("{}", winrt_failure("peer_device_id", e)); return Ok(()); }
                };
                match legacy_flag(&info) {
                    Some(true) => self.begin_connection(request, &id),
                    Some(false) => eprintln!("WIFI_DIRECT_PEER=rejected_not_verified_legacy"),
                    None => {
                        // DeviceInformation default properties can omit the
                        // legacy flag. Request the documented property explicitly,
                        // without blocking the receiver worker on .get().
                        let props = IIterable::<HSTRING>::try_from(vec![HSTRING::from(LEGACY_PROPERTY)])
                            .map_err(|_| "Cannot construct Wi-Fi Direct property request")?;
                        let op = info.Kind().and_then(|kind| {
                            DeviceInformation::CreateFromIdAsyncWithKindAndAdditionalProperties(&id, &props, kind)
                        });
                        match op {
                            Ok(op) => self.verifying = Some(Verifying {
                                operation: Operation { op, deadline: Instant::now() + Duration::from_secs(5) },
                                request, id,
                            }),
                            Err(e) => eprintln!("{}", winrt_failure("legacy_property_request", e)),
                        }
                    }
                }
            }
            Ok(())
        }
    }
    impl Peers {
        fn cleanup(&mut self) -> Result<(), String> {
            self.accepting.store(false, Ordering::Release);
            let result = self.token.take().map_or(Ok(()), |token| {
                self.listener.RemoveConnectionRequested(token)
                    .map_err(|e| {
                        self.token = Some(token); // retain for Drop retry
                        winrt_failure("cleanup_unregister_listener", e)
                    })
            });
            self.verifying = None;
            self.pending = None;
            self.peer = None;
            result
        }
    }
    impl Drop for Peers {
        fn drop(&mut self) {
            if let Err(e) = self.cleanup() { eprintln!("WIFI_DIRECT_CLEANUP=uncertain: {e}"); }
        }
    }

    pub struct ApSession {
        // Drop order matters: reject and close peers, retire publisher, then
        // uninitialize COM on the same dedicated receiver worker.
        peers: Option<Peers>,
        publisher: WindowsLegacyApLifecycle,
        selected: Candidate,
        _apartment: Apartment,
    }

    impl ApSession {
        pub async fn start(selector: &str, ssid: &str, password: &str, shutdown: &AtomicBool) -> Result<Self, String> {
            let apartment = Apartment::new()?;
            no_active_go(&inventory()?)?;
            let config = LegacyApConfig {
                ssid: Some(ssid.into()), passphrase: Some(password.into()), ..Default::default()
            };
            let mut publisher = WindowsLegacyApLifecycle::new(&config).map_err(|e| lifecycle_failure(&e))?;
            let snapshot = publisher.snapshot();
            if snapshot.effective_ssid.as_deref() != Some(ssid) || snapshot.effective_passphrase() != Some(password) {
                return Err("Wi-Fi Direct publisher did not confirm requested credentials".into());
            }
            let mut peers = Peers::new()?;
            // Close the race between initial enumeration and publisher setup.
            no_active_go(&inventory()?)?;
            if shutdown.load(Ordering::Acquire) { return Err("Wi-Fi Direct startup cancelled".into()); }
            let startup = async {
                publisher.start().map_err(|e| lifecycle_failure(&e))?;
                eprintln!("WIFI_DIRECT_PHASE=starting");
                let deadline = Instant::now() + Duration::from_secs(20);
                let mut publisher_reported = false;
                loop {
                    if shutdown.load(Ordering::Acquire) { return Err("Wi-Fi Direct startup cancelled".into()); }
                    let status = publisher.snapshot();
                    if matches!(status.state, LifecycleState::Failed | LifecycleState::Stopped | LifecycleState::Stopping) {
                        return Err(publisher_failure("startup_publisher", &status));
                    }
                    peers.poll(None)?;
                    if status.state == LifecycleState::Started {
                        if !publisher_reported {
                            publisher_reported = true;
                            eprintln!("WIFI_DIRECT_PHASE=publisher_started; waiting for virtual interface and scoped addresses");
                        }
                        if let Some(selected) = select_ready(&inventory()?, selector)? {
                            eprintln!("WIFI_DIRECT_PHASE=interface_candidate_ready (unique newly active virtual adapter; channel unverified)");
                            return Ok(selected);
                        }
                    }
                    if Instant::now() >= deadline {
                        let reason = if publisher_reported {
                            "publisher started, but no unique operational virtual adapter with usable IPv4 and scoped IPv6 addresses"
                        } else {
                            "publisher did not reach Started"
                        };
                        return Err(format!("WIFI_DIRECT_ERROR stage=startup_timeout: {reason} within 20s; check driver/hotspot or use existing LAN/manual hotspot"));
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }.await;
            match startup {
                Ok(selected) => Ok(Self { peers: Some(peers), publisher, selected, _apartment: apartment }),
                Err(error) => {
                    // Explicitly attempt cleanup after a failed/uncertain Start,
                    // and preserve both failures instead of hiding teardown.
                    let cleanup = combine_errors(peers.cleanup(), publisher.cleanup().map_err(|e| lifecycle_failure(&e)));
                    Err(match cleanup {
                        Ok(()) => error,
                        Err(cleanup) => format!("{error}; WIFI_DIRECT_CLEANUP=uncertain: {cleanup}"),
                    })
                }
            }
        }

        pub fn interface(&self) -> &str { &self.selected.id }

        pub fn check(&mut self) -> Result<(), String> {
            let status = self.publisher.snapshot();
            if status.state != LifecycleState::Started {
                return Err(publisher_failure("publisher_lost", &status));
            }
            if select_ready(&inventory()?, &self.selected.id)?.as_ref() != Some(&self.selected) {
                return Err("Wi-Fi Direct interface identity or addresses changed; restart explicitly".into());
            }
            if let Some(peers) = self.peers.as_mut() { peers.poll(Some(&self.selected))?; }
            Ok(())
        }

        pub fn cleanup(mut self) -> Result<(), String> {
            let peer_result = self.peers.take().map_or(Ok(()), |mut peers| peers.cleanup());
            let result = combine_errors(peer_result, self.publisher.cleanup().map_err(|e| lifecycle_failure(&e)));
            match result {
                Ok(()) => { eprintln!("WIFI_DIRECT_PHASE=publisher_stopped"); Ok(()) }
                Err(e) => Err(format!("WIFI_DIRECT_CLEANUP=uncertain: {e}")),
            }
        }
    }
}

#[cfg(windows)]
pub use native::ApSession;

#[cfg(not(windows))]
pub struct ApSession;
#[cfg(not(windows))]
impl ApSession {
    pub async fn start(_: &str, _: &str, _: &str, _: &std::sync::atomic::AtomicBool) -> Result<Self, String> {
        Err("Wi-Fi Direct AP is supported only on Windows".into())
    }
    pub fn interface(&self) -> &str { unreachable!() }
    pub fn check(&mut self) -> Result<(), String> { unreachable!() }
    pub fn cleanup(self) -> Result<(), String> { unreachable!() }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn candidate(id: &str, up: bool, ready: bool) -> Candidate {
        Candidate { id: id.into(), name: format!("alias-{id}"), up,
            addresses: ready.then(|| vec!["192.0.2.1:0".parse().unwrap(), "[fe80::1%5]:0".parse().unwrap()]) }
    }
    #[test]
    fn native_error_code_is_stable_and_cleanup_keeps_original_failure() {
        assert_eq!(native_diagnostic("peer_status", 0x80070005),
            "WIFI_DIRECT_ERROR stage=peer_status HRESULT=0x80070005");
        assert_eq!(combine_errors(Err("startup".into()), Err("cleanup".into())),
            Err("startup; cleanup".into()));
        assert_eq!(combine_errors(Ok(()), Err("cleanup".into())),
            Err("cleanup".into()));
        assert_eq!(combine_errors(Err("startup".into()), Ok(())),
            Err("startup".into()));
        assert_eq!(combine_errors(Ok(()), Ok(())), Ok(()));
    }

    #[test]
    fn passphrase_shape_requires_8_to_63_printable_ascii() {
        assert!(valid_wpa_passphrase("12345678"));
        assert!(valid_wpa_passphrase(&"x".repeat(63)));
        assert!(valid_wpa_passphrase(" !~#$%^&*"));
        assert!(!valid_wpa_passphrase(""));
        assert!(!valid_wpa_passphrase("1234567"));
        assert!(!valid_wpa_passphrase(&"x".repeat(64)));
        assert!(!valid_wpa_passphrase("goodpass\n"));
        assert!(!valid_wpa_passphrase("good pass\u{7f}"));
    }

    #[test]
    fn reject_preexisting_go() {
        assert!(no_active_go(&[candidate("a", true, false)]).is_err());
        assert!(no_active_go(&[candidate("a", false, false)]).is_ok());
    }
    #[test]
    fn wait_for_addresses_and_match_exact_selector() {
        assert_eq!(select_ready(&[candidate("a", true, false)], "auto").unwrap(), None);
        let c = candidate("a", true, true);
        for selector in ["auto", "a", "A", "{A}", "alias-a"] {
            assert_eq!(select_ready(&[c.clone()], selector).unwrap(), Some(c.clone()));
        }
        assert!(select_ready(&[c], "Wi-Fi").is_err());
    }
    #[test]
    fn refuse_multiple_active_candidates_even_if_one_not_ready() {
        assert!(select_ready(&[candidate("a", true, true), candidate("b", true, false)], "a").is_err());
        assert_eq!(select_ready(&[candidate("a", false, true)], "auto").unwrap(), None);
    }
    #[test]
    fn preflight_selector_validation_is_inventory_only_and_fail_closed() {
        let down = [candidate("a-guid", false, false), candidate("b-guid", false, false)];
        // Blank selector and an already-active GO fail before any matching.
        assert!(validate_preflight_selector(" ", &down).is_err());
        assert!(validate_preflight_selector("auto", &[candidate("a", true, true)]).is_err());
        assert!(validate_preflight_selector("a", &[candidate("a", true, true)]).is_err());
        // Auto passes with no pre-enumerated adapter (runtime selection
        // fails closed if none appears) and is case-insensitive, matching
        // select_ready.
        assert!(validate_preflight_selector("auto", &[]).is_ok());
        assert!(validate_preflight_selector("AUTO", &down).is_ok());
        assert_eq!(select_ready(&[candidate("a", true, true)], "AUTO").unwrap(),
            select_ready(&[candidate("a", true, true)], "auto").unwrap());
        // Explicit selectors must match exactly one enumerated adapter by
        // GUID (any case, braces optional) or exact name.
        for selector in ["a-guid", "A-GUID", "{A-GUID}", "alias-a-guid"] {
            assert!(validate_preflight_selector(selector, &down).is_ok(), "{selector}");
        }
        // Unknown explicit selectors fail in preflight, including when the
        // inventory is empty, instead of passing readiness and timing out
        // at Start.
        assert!(validate_preflight_selector("Wi-Fi", &down).is_err());
        assert!(validate_preflight_selector("a-guid", &[]).is_err());
        // Two adapters sharing a name make an explicit name selector
        // ambiguous; GUID selection stays usable.
        let dup = [candidate("g1", false, false), candidate("g2", false, false)];
        let mut dup = dup;
        dup[1].name = dup[0].name.clone();
        assert!(validate_preflight_selector(&dup[0].name.clone(), &dup).is_err());
        assert!(validate_preflight_selector("g2", &dup).is_ok());
    }
}



/// Read-only setup check: enumerate adapters and validate the selector
/// against that inventory. Never create or start a publisher here, so
/// readiness and the Start preflight cannot activate a radio.
#[cfg(windows)]
pub fn preflight(selector: &str) -> Result<(), String> {
    if selector.trim().is_empty() { return Err("Select auto or an explicit Wi-Fi Direct adapter".into()); }
    let adapters = catplay_netif::wifi_direct_adapters().map_err(|e| format!("Wi-Fi Direct adapter inventory: {e}"))?;
    let candidates: Vec<Candidate> = adapters.into_iter().map(|a| Candidate {
        id: a.id, name: a.name, up: a.up, addresses: a.addresses,
    }).collect();
    validate_preflight_selector(selector, &candidates)
}
