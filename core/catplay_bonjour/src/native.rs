use std::{
    collections::HashMap,
    ffi::c_void,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    ptr::{NonNull, null, null_mut},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use log::{debug, info, warn};
use tokio::sync::broadcast;
use windows_sys::Win32::{
    Foundation::{DNS_REQUEST_PENDING, ERROR_SUCCESS},
    NetworkManagement::Dns::{
        DNS_QUERY_REQUEST_VERSION1, DNS_SERVICE_BROWSE_REQUEST, DNS_SERVICE_CANCEL, DNS_SERVICE_INSTANCE, DNS_SERVICE_REGISTER_REQUEST,
        DNS_SERVICE_RESOLVE_REQUEST, DNS_TYPE_PTR, DnsFree, DnsFreeRecordList, DnsServiceBrowse, DnsServiceBrowseCancel,
        DnsServiceConstructInstance, DnsServiceDeRegister, DnsServiceFreeInstance, DnsServiceRegister, DnsServiceResolve,
        DnsServiceResolveCancel,
    },
    UI::WindowsAndMessaging::{DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage},
};

use crate::{
    BackendEvent, BonjourMeta, BonjourType, MdnsBackend, ReannounceOutcome, RegistrationStatus,
    backend::{RegistrationToken, is_terminal, mark_status},
    interface::{InterfaceSnapshot, MulticastFamily},
    native_policy::{NativeFamilyPlan, admit_resolved_instance, plan_registration},
    portable::{meta_from_service_parts, split_fullname, validate_registration_meta},
};

const ERROR_CANCELLED: u32 = 1223;
const RECONCILE_INTERVAL: Duration = Duration::from_secs(10);

/// A successfully started asynchronous DNS-SD operation reports
/// DNS_REQUEST_PENDING; ERROR_SUCCESS is accepted for a synchronous path.
fn request_started(status: u32) -> bool {
    status == ERROR_SUCCESS || status == DNS_REQUEST_PENDING as u32
}

struct OwnedInstance(NonNull<DNS_SERVICE_INSTANCE>);

// DNSAPI owns the allocation. The pointer is immutable after construction and
// is retained by callback context through cancellation and final completion.
unsafe impl Send for OwnedInstance {}
unsafe impl Sync for OwnedInstance {}

impl Drop for OwnedInstance {
    fn drop(&mut self) {
        unsafe { DnsServiceFreeInstance(self.0.as_ptr()) };
    }
}

impl OwnedInstance {
    #[cfg(test)]
    fn get(&self) -> &DNS_SERVICE_INSTANCE {
        unsafe { self.0.as_ref() }
    }
}

fn wide(value: &str) -> io::Result<Vec<u16>> {
    if value.contains('\0') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "NUL is not valid in DNS-SD metadata"));
    }
    Ok(value.encode_utf16().chain(Some(0)).collect())
}

unsafe fn read_wide(value: *const u16) -> Option<String> {
    if value.is_null() {
        return None;
    }
    let mut len = 0usize;
    while len < 65_536 && unsafe { *value.add(len) } != 0 {
        len += 1;
    }
    if len == 65_536 {
        return None;
    }
    Some(String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(value, len) }))
}

// Windows documents IP4_ADDRESS in host byte order, with 127.0.0.1 represented
// as 0x7f000001. Converting through big-endian bytes preserves the first octet
// as the most-significant byte on both little- and big-endian hosts.
fn ipv4_to_dnsapi(value: Ipv4Addr) -> u32 {
    u32::from_be_bytes(value.octets())
}

fn ipv4_from_dnsapi(value: u32) -> Ipv4Addr {
    Ipv4Addr::from(value.to_be_bytes())
}

fn instance_addresses(instance: &DNS_SERVICE_INSTANCE) -> Vec<IpAddr> {
    let mut addresses = Vec::new();
    if !instance.ip4Address.is_null() {
        let value = unsafe { *instance.ip4Address };
        addresses.push(IpAddr::V4(ipv4_from_dnsapi(value)));
    }
    if !instance.ip6Address.is_null() {
        let value = unsafe { (*instance.ip6Address).IP6Byte };
        addresses.push(IpAddr::V6(Ipv6Addr::from(value)));
    }
    addresses
}

fn instance_properties(instance: &DNS_SERVICE_INSTANCE) -> HashMap<String, String> {
    let mut properties = HashMap::new();
    if instance.dwPropertyCount != 0 && (instance.keys.is_null() || instance.values.is_null()) {
        return properties;
    }
    for index in 0..instance.dwPropertyCount as usize {
        let key = unsafe { instance.keys.add(index) };
        let value = unsafe { instance.values.add(index) };
        if let (Some(key), Some(value)) = (unsafe { read_wide(*key) }, unsafe { read_wide(*value) }) {
            properties.insert(key, value);
        }
    }
    properties
}

fn construct_instance(meta: &BonjourMeta, plan: &NativeFamilyPlan) -> io::Result<Arc<OwnedInstance>> {
    validate_registration_meta(meta)?;
    if plan.index == 0 || plan.addresses.len() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "native DNS-SD requires one nonzero scoped address",
        ));
    }
    let name = wide(&meta.fullname)?;
    let host = wide(&meta.hostname)?;
    let mut pairs = meta.txt.iter().collect::<Vec<_>>();
    pairs.sort_by_key(|(key, _)| *key);
    let keys: Vec<_> = pairs
        .iter()
        .map(|(key, _)| wide(key))
        .collect::<io::Result<_>>()?;
    let values: Vec<_> = pairs
        .iter()
        .map(|(_, value)| wide(value))
        .collect::<io::Result<_>>()?;
    let key_ptrs: Vec<_> = keys.iter().map(|key| key.as_ptr()).collect::<Vec<_>>();
    let value_ptrs: Vec<_> = values
        .iter()
        .map(|value| value.as_ptr())
        .collect::<Vec<_>>();

    let (ip4, ip6) = match plan.addresses[0] {
        IpAddr::V4(ip) => (ipv4_to_dnsapi(ip), None),
        IpAddr::V6(ip) => {
            let mut value = windows_sys::Win32::NetworkManagement::Dns::IP6_ADDRESS { IP6Byte: [0; 16] };
            value.IP6Byte = ip.octets();
            (0, Some(value))
        }
    };
    let instance = NonNull::new(unsafe {
        DnsServiceConstructInstance(
            name.as_ptr(),
            host.as_ptr(),
            if ip6.is_none() { &ip4 } else { null() },
            ip6.as_ref().map_or(null(), |value| value),
            meta.port,
            0,
            0,
            keys.len() as u32,
            if keys.is_empty() { null() } else { key_ptrs.as_ptr() },
            if values.is_empty() { null() } else { value_ptrs.as_ptr() },
        )
    })
    .ok_or_else(|| io::Error::other("DnsServiceConstructInstance returned null"))?;
    let instance = Arc::new(OwnedInstance(instance));
    // The request and the instance carry the same nonzero family index.
    unsafe { instance.0.as_ptr().as_mut().unwrap().dwInterfaceIndex = plan.index };
    Ok(instance)
}

#[derive(Clone, Debug)]
enum ContextKind {
    Register {
        registration_id: u64,
        fullname: String,
        family: MulticastFamily,
        /// Address of the `DNS_SERVICE_INSTANCE` this backend keeps alive.
        /// A completion may report a caller-owned copy at another address.
        instance: usize,
    },
    Resolve {
        fullname: String,
        family: MulticastFamily,
        ttl: u32,
    },
    Browse {
        service_type: String,
        family: MulticastFamily,
    },
}

struct CallbackContext {
    id: u64,
    kind: ContextKind,
    expected_index: u32,
    tx: mpsc::Sender<Callback>,
}

// DNSAPI retains a pointer to the CallbackContext allocation, but does not own
// an Arc reference. The worker's pending map keeps that allocation alive for
// every callback and drops it only after terminal completion.
fn context_raw(context: &Arc<CallbackContext>) -> *mut c_void {
    Arc::as_ptr(context).cast_mut().cast()
}

unsafe fn callback_context<'a>(value: *const c_void) -> Option<&'a CallbackContext> {
    if value.is_null() {
        None
    } else {
        Some(unsafe { &*value.cast::<CallbackContext>() })
    }
}

unsafe extern "system" fn register_callback(status: u32, context: *const c_void, instance: *const DNS_SERVICE_INSTANCE) {
    let context = unsafe { callback_context(context) };
    // The completion owns every non-null instance it reports, except when it
    // aliases the one this backend already holds for the request (then the
    // pending operation's OwnedInstance frees it once).
    if !instance.is_null()
        && !matches!(
            context.map(|context| &context.kind),
            Some(ContextKind::Register { instance: expected, .. }) if *expected == instance as usize
        )
    {
        unsafe { DnsServiceFreeInstance(instance) };
    }
    let Some(context) = context else {
        return;
    };
    let _ = context
        .tx
        .send(Callback::Register { id: context.id, status });
}

unsafe extern "system" fn resolve_callback(status: u32, context: *const c_void, instance: *const DNS_SERVICE_INSTANCE) {
    let context = unsafe { callback_context(context) };
    let resolved = if status == ERROR_SUCCESS && !instance.is_null() {
        let instance = unsafe { &*instance };
        Some(ResolvedInstance {
            index: instance.dwInterfaceIndex,
            fullname: unsafe { read_wide(instance.pszInstanceName) },
            hostname: unsafe { read_wide(instance.pszHostName) },
            port: instance.wPort,
            addresses: instance_addresses(instance),
            properties: instance_properties(instance),
        })
    } else {
        None
    };
    // Every non-null resolve result is caller-owned.
    if !instance.is_null() {
        unsafe { DnsServiceFreeInstance(instance) };
    }
    let Some(context) = context else {
        return;
    };
    let _ = context.tx.send(Callback::Resolve {
        id: context.id,
        status,
        resolved,
    });
}

struct OwnedRecordList(*const windows_sys::Win32::NetworkManagement::Dns::DNS_RECORDW);

impl Drop for OwnedRecordList {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // DnsFree(..., DnsFreeRecordList) is the windows-sys spelling of
            // the DNS-SD DnsRecordListFree contract for pQueryRecords.
            unsafe { DnsFree(self.0.cast(), DnsFreeRecordList) };
        }
    }
}

fn browse_records(record: *const windows_sys::Win32::NetworkManagement::Dns::DNS_RECORDW) -> Vec<BrowseRecord> {
    let mut records = Vec::new();
    let mut current = record;
    while !current.is_null() {
        let value = unsafe { &*current };
        if value.wType == DNS_TYPE_PTR {
            let target = unsafe { read_wide(value.Data.PTR.pNameHost) };
            let service_type = unsafe { read_wide(value.pName) };
            if let (Some(target), Some(service_type)) = (target, service_type) {
                records.push(BrowseRecord {
                    target,
                    service_type,
                    ttl: value.dwTtl,
                });
            }
        }
        current = value.pNext;
    }
    records
}

unsafe extern "system" fn browse_callback(
    status: u32,
    context: *const c_void,
    record: *const windows_sys::Win32::NetworkManagement::Dns::DNS_RECORDW,
) {
    // Free every non-null result list, including error callbacks and callbacks
    // whose context is no longer present.
    let _record_list = OwnedRecordList(record);
    let Some(context) = (unsafe { callback_context(context) }) else {
        return;
    };
    let records = browse_records(record);
    let _ = context.tx.send(Callback::Browse {
        id: context.id,
        status,
        records,
    });
}

#[derive(Clone, Debug)]
struct ResolvedInstance {
    index: u32,
    fullname: Option<String>,
    hostname: Option<String>,
    port: u16,
    addresses: Vec<IpAddr>,
    properties: HashMap<String, String>,
}

#[derive(Clone, Debug)]
struct BrowseRecord {
    target: String,
    service_type: String,
    ttl: u32,
}

enum Callback {
    Register {
        id: u64,
        status: u32,
    },
    Resolve {
        id: u64,
        status: u32,
        resolved: Option<ResolvedInstance>,
    },
    Browse {
        id: u64,
        status: u32,
        records: Vec<BrowseRecord>,
    },
}

impl Callback {
    fn id(&self) -> u64 {
        match *self {
            Self::Register { id, .. } | Self::Resolve { id, .. } | Self::Browse { id, .. } => id,
        }
    }
}

struct FamilyRegistration {
    // DNSAPI retains these addresses until the terminal callback. Box each
    // input so moving the pending operation cannot invalidate the pointers.
    request: Box<DNS_SERVICE_REGISTER_REQUEST>,
    _instance: Arc<OwnedInstance>,
    /// The registration completion was processed.
    registered: bool,
    /// DnsServiceDeRegister was issued; its completion is outstanding.
    deregister_started: bool,
    /// Stop requested before the registration completion arrived.
    abandon: bool,
}

struct Browser {
    _query_name: Box<[u16]>,
    request: Box<DNS_SERVICE_BROWSE_REQUEST>,
    cancel: Box<DNS_SERVICE_CANCEL>,
    cancel_requested: bool,
}

struct ResolveOperation {
    _query_name: Box<[u16]>,
    request: Box<DNS_SERVICE_RESOLVE_REQUEST>,
    cancel: Box<DNS_SERVICE_CANCEL>,
    cancel_requested: bool,
}

struct BrowserHandle {
    id: u64,
}

enum OperationState {
    Register(FamilyRegistration),
    Browse(Browser),
    Resolve(ResolveOperation),
}

struct PendingOperation {
    context: Arc<CallbackContext>,
    state: OperationState,
}

struct NativeRegistration {
    id: u64,
    meta: BonjourMeta,
    token: RegistrationToken,
    auto_ips: bool,
    families: Vec<u64>,
}

struct NativeObserved {
    meta: BonjourMeta,
    expires_at: Instant,
}

enum Command {
    Register {
        meta: BonjourMeta,
        reply: mpsc::Sender<io::Result<RegistrationToken>>,
    },
    Unregister {
        meta: BonjourMeta,
        token: RegistrationToken,
    },
    Reannounce {
        fullname: String,
        token: RegistrationToken,
    },
    Query {
        service_type: String,
    },
    Shutdown,
}

pub(crate) struct NativeBackend {
    disabled: Arc<AtomicBool>,
    observed: Arc<Mutex<HashMap<String, NativeObserved>>>,
    event_tx: broadcast::Sender<BackendEvent>,
    command_tx: mpsc::Sender<Command>,
}

impl NativeBackend {
    pub(crate) fn new(iface: &str, btype: BonjourType) -> io::Result<Self> {
        let snapshot = InterfaceSnapshot::resolve(iface, btype)?;
        let (event_tx, _) = broadcast::channel(128);
        let (command_tx, command_rx) = mpsc::channel();
        let (callback_tx, callback_rx) = mpsc::channel();
        let observed = Arc::new(Mutex::new(HashMap::new()));
        let disabled = Arc::new(AtomicBool::new(false));
        let worker_snapshot = Arc::new(Mutex::new(snapshot));
        let worker_observed = observed.clone();
        let worker_disabled = disabled.clone();
        let worker_events = event_tx.clone();

        thread::Builder::new()
            .name("catplay-bonjour-dnsapi".into())
            .spawn(move || {
                let mut worker = NativeWorker {
                    btype,
                    disabled: worker_disabled,
                    snapshot: worker_snapshot,
                    observed: worker_observed,
                    event_tx: worker_events,
                    callback_tx,
                    registrations: HashMap::new(),
                    browsers: HashMap::new(),
                    pending_resolves: HashMap::new(),
                    pending: HashMap::new(),
                    next_id: 1,
                    shutting_down: false,
                };
                worker.run(command_rx, callback_rx);
            })?;
        Ok(Self {
            disabled,
            observed,
            event_tx,
            command_tx,
        })
    }

    fn send(&self, command: Command) -> io::Result<()> {
        self.command_tx
            .send(command)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "Windows DNS-SD worker stopped"))
    }
}

impl Drop for NativeBackend {
    fn drop(&mut self) {
        // The worker keeps every request the DNSAPI may still reference alive
        // until the outstanding completions have been processed.
        let _ = self.send(Command::Shutdown);
    }
}

impl MdnsBackend for NativeBackend {
    fn register(&self, meta: &BonjourMeta) -> io::Result<RegistrationToken> {
        if self.disabled.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::AddrNotAvailable, "native DNS-SD backend is disabled"));
        }
        let (reply, response) = mpsc::channel();
        self.send(Command::Register { meta: meta.clone(), reply })?;
        response
            .recv()
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "Windows DNS-SD worker stopped"))?
    }

    fn unregister(&self, meta: &BonjourMeta, token: &RegistrationToken) {
        let _ = self.send(Command::Unregister {
            meta: meta.clone(),
            token: token.clone(),
        });
    }

    fn reannounce(&self, fullname: &str, token: &RegistrationToken) -> ReannounceOutcome {
        if is_terminal(token) {
            return ReannounceOutcome::NotActive;
        }
        let _ = self.send(Command::Reannounce {
            fullname: fullname.to_string(),
            token: token.clone(),
        });
        // Windows DNS-SD owns refresh/TTL; we do not synthesize goodbye/re-register.
        // Report unsupported (no active packet sent) rather than claiming equivalence.
        ReannounceOutcome::Unsupported
    }

    fn subscribe(&self) -> broadcast::Receiver<BackendEvent> {
        self.event_tx.subscribe()
    }

    fn snapshot_service(&self, service_type: &str) -> Vec<BonjourMeta> {
        if self.disabled.load(Ordering::Acquire) {
            return Vec::new();
        }
        self.observed
            .lock()
            .unwrap()
            .values()
            .filter(|observed| observed.meta.service_type == service_type)
            .map(|observed| observed.meta.clone())
            .collect()
    }

    fn query_service(&self, service_type: &str) {
        let _ = self.send(Command::Query {
            service_type: service_type.to_string(),
        });
    }
}

struct NativeWorker {
    btype: BonjourType,
    disabled: Arc<AtomicBool>,
    snapshot: Arc<Mutex<InterfaceSnapshot>>,
    observed: Arc<Mutex<HashMap<String, NativeObserved>>>,
    event_tx: broadcast::Sender<BackendEvent>,
    callback_tx: mpsc::Sender<Callback>,
    registrations: HashMap<String, NativeRegistration>,
    browsers: HashMap<(String, MulticastFamily), BrowserHandle>,
    pending_resolves: HashMap<(String, MulticastFamily), u64>,
    pending: HashMap<u64, PendingOperation>,
    next_id: u64,
    shutting_down: bool,
}

impl NativeWorker {
    fn run(&mut self, commands: mpsc::Receiver<Command>, callbacks: mpsc::Receiver<Callback>) {
        let mut last_reconcile = Instant::now();
        let mut last_expiry = Instant::now();
        loop {
            while let Ok(callback) = callbacks.try_recv() {
                self.on_callback(callback);
            }
            match commands.recv_timeout(Duration::from_millis(50)) {
                Ok(Command::Register { meta, reply }) => {
                    let result = self.register(meta);
                    let _ = reply.send(result);
                }
                Ok(Command::Unregister { meta, token }) => self.unregister(&meta, &token),
                Ok(Command::Reannounce { fullname, token }) => {
                    if self
                        .registrations
                        .get(&fullname)
                        .is_some_and(|registration| Arc::ptr_eq(&registration.token, &token) && !is_terminal(&registration.token))
                    {
                        // Windows DNS-SD owns refresh/TTL. Avoid a raw packet or
                        // goodbye/new-registration cycle for this compatibility hook.
                        debug!("native DNS-SD registration {fullname} remains active");
                    }
                }
                Ok(Command::Query { service_type }) => self.query(&service_type),
                Ok(Command::Shutdown) => {
                    self.disable();
                    self.shutting_down = true;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.disable();
                    self.shutting_down = true;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }

            let mut message: MSG = unsafe { std::mem::zeroed() };
            while unsafe { PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) } != 0 {
                unsafe {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }

            let now = Instant::now();
            if now.duration_since(last_reconcile) >= RECONCILE_INTERVAL {
                last_reconcile = now;
                if let Err(err) = self.reconcile() {
                    warn!("native DNS-SD reconcile failed closed: {err}");
                    self.disable();
                }
            }
            if now.duration_since(last_expiry) >= Duration::from_secs(1) {
                last_expiry = now;
                self.expire_observed(now);
            }
            if self.shutting_down && self.pending.is_empty() {
                return;
            }
        }
    }

    fn allocate_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    fn allocate_pending(&mut self, kind: ContextKind, expected_index: u32, state: impl FnOnce(u64, *mut c_void) -> OperationState) -> u64 {
        let id = self.allocate_id();
        let context = Arc::new(CallbackContext {
            id,
            kind,
            expected_index,
            tx: self.callback_tx.clone(),
        });
        let raw = context_raw(&context);
        self.pending.insert(
            id,
            PendingOperation {
                context,
                state: state(id, raw),
            },
        );
        id
    }

    fn register(&mut self, meta: BonjourMeta) -> io::Result<RegistrationToken> {
        let auto_ips = meta.ips.is_empty();
        self.start_registration(meta, crate::backend::registration_token(RegistrationStatus::Pending), auto_ips)
    }

    fn start_registration(&mut self, meta: BonjourMeta, token: RegistrationToken, auto_ips: bool) -> io::Result<RegistrationToken> {
        if self.disabled.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::AddrNotAvailable, "native DNS-SD backend is disabled"));
        }
        validate_registration_meta(&meta)?;
        let snapshot = self.snapshot.lock().unwrap().clone();
        if meta.iface != snapshot.name && meta.iface != snapshot.selector {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "registration interface does not match pinned adapter",
            ));
        }
        let plans = plan_registration(&snapshot, &meta.ips, self.btype)?;
        let registration_id = self.allocate_id();
        let mut registration = NativeRegistration {
            id: registration_id,
            auto_ips,
            meta,
            token: token.clone(),
            families: Vec::new(),
        };

        let instances = plans
            .iter()
            .map(|plan| construct_instance(&registration.meta, plan))
            .collect::<io::Result<Vec<_>>>()?;
        for (plan, instance) in plans.into_iter().zip(instances) {
            let instance_ptr = instance.0.as_ptr() as usize;
            let id = self.allocate_pending(
                ContextKind::Register {
                    registration_id,
                    fullname: registration.meta.fullname.clone(),
                    family: plan.family,
                    instance: instance_ptr,
                },
                plan.index,
                |_, raw| {
                    let request = Box::new(DNS_SERVICE_REGISTER_REQUEST {
                        Version: DNS_QUERY_REQUEST_VERSION1,
                        InterfaceIndex: plan.index,
                        pServiceInstance: instance.0.as_ptr(),
                        pRegisterCompletionCallback: Some(register_callback),
                        pQueryContext: raw,
                        hCredentials: null_mut(),
                        unicastEnabled: 0,
                    });
                    OperationState::Register(FamilyRegistration {
                        request,
                        _instance: instance,
                        registered: false,
                        deregister_started: false,
                        abandon: false,
                    })
                },
            );
            let status = {
                let pending = self.pending.get_mut(&id).unwrap();
                let OperationState::Register(family) = &mut pending.state else {
                    unreachable!()
                };
                // pCancel is optional; this backend lets a pending registration
                // complete and deregisters from its completion callback.
                unsafe { DnsServiceRegister(&*family.request, null_mut()) }
            };
            if !request_started(status) {
                // A failed start delivers no completion: release the context
                // and its OwnedInstance (DnsServiceFreeInstance) here.
                self.pending.remove(&id);
                mark_status(&token, RegistrationStatus::Failed);
                self.deactivate_families(&registration.families);
                return Err(io::Error::other(format!("DnsServiceRegister failed with status {status}")));
            }
            registration.families.push(id);
        }

        let fullname = registration.meta.fullname.clone();
        let event_meta = registration.meta.clone();
        if let Some(old) = self.registrations.insert(fullname.clone(), registration) {
            mark_status(&old.token, RegistrationStatus::Closed);
            self.deactivate_families(&old.families);
        }
        info!("started native DNS-SD registration for {fullname}");
        let _ = self.event_tx.send(BackendEvent::Resolved(event_meta));
        Ok(token)
    }

    fn unregister(&mut self, meta: &BonjourMeta, token: &RegistrationToken) {
        let Some(registration) = self.registrations.get(&meta.fullname) else {
            warn!("ignoring stale native unregister for {}", meta.fullname);
            return;
        };
        if !Arc::ptr_eq(&registration.token, token) {
            warn!("ignoring stale native unregister token for {}", meta.fullname);
            return;
        }
        let registration = self.registrations.remove(&meta.fullname).unwrap();
        mark_status(&registration.token, RegistrationStatus::Closed);
        self.deactivate_families(&registration.families);
        let _ = self.event_tx.send(BackendEvent::Removed {
            service_type: registration.meta.service_type,
            fullname: registration.meta.fullname,
        });
    }

    fn deactivate_families(&mut self, families: &[u64]) {
        for &id in families {
            self.deactivate_family(id);
        }
    }

    fn deactivate_family(&mut self, id: u64) {
        let Some(pending) = self.pending.get_mut(&id) else {
            // A terminal callback already reclaimed this family.
            return;
        };
        let OperationState::Register(family) = &mut pending.state else {
            return;
        };
        if family.deregister_started {
            return;
        }
        if !family.registered {
            // The registration completion is still outstanding. Deregister
            // from that callback so the request, instance and context stay
            // alive for exactly one callback at a time.
            family.abandon = true;
            return;
        }
        family.deregister_started = true;
        // DnsServiceDeRegister requires a null pCancel.
        let status = unsafe { DnsServiceDeRegister(&*family.request, null_mut()) };
        if !request_started(status) {
            warn!("DnsServiceDeRegister failed with status {status}; keeping the request alive");
        }
    }

    fn query(&mut self, service_type: &str) {
        if self.disabled.load(Ordering::Acquire) {
            return;
        }
        let snapshot = self.snapshot.lock().unwrap().clone();
        for family in [MulticastFamily::Ipv4, MulticastFamily::Ipv6] {
            if !family.allows(self.btype)
                || self
                    .browsers
                    .contains_key(&(service_type.to_string(), family))
            {
                continue;
            }
            let index = match snapshot.index_for(family) {
                Ok(index) => index,
                Err(err) => {
                    warn!("cannot start {family:?} DNS-SD browser: {err}");
                    continue;
                }
            };
            let mut query_name = match wide(service_type) {
                Ok(name) => name.into_boxed_slice(),
                Err(err) => {
                    warn!("invalid DNS-SD browse name: {err}");
                    continue;
                }
            };
            let id = self.allocate_pending(
                ContextKind::Browse {
                    service_type: service_type.to_string(),
                    family,
                },
                index,
                |_, raw| {
                    let request = Box::new(DNS_SERVICE_BROWSE_REQUEST {
                        Version: DNS_QUERY_REQUEST_VERSION1,
                        InterfaceIndex: index,
                        QueryName: query_name.as_mut_ptr(),
                        Anonymous: windows_sys::Win32::NetworkManagement::Dns::DNS_SERVICE_BROWSE_REQUEST_0 {
                            pBrowseCallback: Some(browse_callback),
                        },
                        pQueryContext: raw,
                    });
                    OperationState::Browse(Browser {
                        _query_name: query_name,
                        request,
                        cancel: Box::new(unsafe { std::mem::zeroed() }),
                        cancel_requested: false,
                    })
                },
            );
            let status = {
                let pending = self.pending.get_mut(&id).unwrap();
                let OperationState::Browse(browser) = &mut pending.state else {
                    unreachable!()
                };
                unsafe { DnsServiceBrowse(&*browser.request, browser.cancel.as_mut()) }
            };
            if !request_started(status as u32) {
                self.pending.remove(&id);
                warn!("DnsServiceBrowse failed for {service_type} with status {status}");
                continue;
            }
            self.browsers
                .insert((service_type.to_string(), family), BrowserHandle { id });
            info!("started native {family:?} DNS-SD browser for {service_type} on index {index}");
        }
    }

    fn cancel_browser(&mut self, id: u64) {
        let Some(pending) = self.pending.get_mut(&id) else {
            return;
        };
        let OperationState::Browse(browser) = &mut pending.state else {
            return;
        };
        if browser.cancel_requested {
            return;
        }
        browser.cancel_requested = true;
        let status = unsafe { DnsServiceBrowseCancel(&*browser.cancel) };
        // Keep the context until the cancellation completion arrives: a
        // queued browse callback may still reference it.
        if status as u32 != ERROR_SUCCESS {
            debug!("DnsServiceBrowseCancel returned {status}; waiting for its completion");
        }
    }

    fn cancel_resolve(&mut self, id: u64) {
        let Some(pending) = self.pending.get_mut(&id) else {
            return;
        };
        let OperationState::Resolve(resolve) = &mut pending.state else {
            return;
        };
        if resolve.cancel_requested {
            return;
        }
        resolve.cancel_requested = true;
        let status = unsafe { DnsServiceResolveCancel(&*resolve.cancel) };
        // Keep the context until the cancellation completion arrives: the
        // resolve callback runs for each result.
        if status as u32 != ERROR_SUCCESS {
            debug!("DnsServiceResolveCancel returned {status}; waiting for its completion");
        }
    }

    fn cancel_resolves(&mut self, fullname: &str, family: MulticastFamily) {
        let ids = self
            .pending
            .iter()
            .filter_map(|(id, pending)| match &pending.context.kind {
                ContextKind::Resolve {
                    fullname: name,
                    family: expected,
                    ..
                } if name == fullname && *expected == family => Some(*id),
                _ => None,
            })
            .collect::<Vec<_>>();
        for id in ids {
            self.cancel_resolve(id);
        }
        self.pending_resolves
            .remove(&(fullname.to_string(), family));
    }

    fn start_resolve(&mut self, record: &BrowseRecord, family: MulticastFamily) -> io::Result<()> {
        let key = (record.target.clone(), family);
        if self.pending_resolves.contains_key(&key) {
            return Ok(());
        }
        let snapshot = self.snapshot.lock().unwrap().clone();
        let index = snapshot.index_for(family)?;
        let mut query_name = wide(&record.target)?.into_boxed_slice();
        let id = self.allocate_pending(
            ContextKind::Resolve {
                fullname: record.target.clone(),
                family,
                ttl: record.ttl,
            },
            index,
            |_, raw| {
                let request = Box::new(DNS_SERVICE_RESOLVE_REQUEST {
                    Version: DNS_QUERY_REQUEST_VERSION1,
                    InterfaceIndex: index,
                    QueryName: query_name.as_mut_ptr(),
                    pResolveCompletionCallback: Some(resolve_callback),
                    pQueryContext: raw,
                });
                OperationState::Resolve(ResolveOperation {
                    _query_name: query_name,
                    request,
                    cancel: Box::new(unsafe { std::mem::zeroed() }),
                    cancel_requested: false,
                })
            },
        );
        let status = {
            let pending = self.pending.get_mut(&id).unwrap();
            let OperationState::Resolve(resolve) = &mut pending.state else {
                unreachable!()
            };
            unsafe { DnsServiceResolve(&*resolve.request, resolve.cancel.as_mut()) }
        };
        if !request_started(status as u32) {
            self.pending.remove(&id);
            return Err(io::Error::other(format!("DnsServiceResolve failed with status {status}")));
        }
        self.pending_resolves.insert(key, id);
        Ok(())
    }

    fn on_callback(&mut self, callback: Callback) {
        let id = callback.id();
        let Some(context) = self.pending.get(&id).map(|pending| pending.context.clone()) else {
            return;
        };
        match callback {
            Callback::Register { status, .. } => {
                let ContextKind::Register {
                    registration_id,
                    fullname,
                    family,
                    ..
                } = context.kind.clone()
                else {
                    unreachable!()
                };
                // Take the operation out while inspecting it so the DNSAPI
                // completion is the only thing that can reclaim it.
                let Some(mut pending) = self.pending.remove(&id) else {
                    return;
                };
                let OperationState::Register(register) = &mut pending.state else {
                    unreachable!()
                };
                let mut keep = false;
                if !register.registered {
                    if status == ERROR_SUCCESS {
                        register.registered = true;
                        if let Some(reg) = self
                            .registrations
                            .get(&fullname)
                            .filter(|registration| registration.id == registration_id)
                        {
                            // Move Pending->Active on the first successful family
                            // callback; keep Active if another family confirmed.
                            crate::backend::mark_active(&reg.token);
                        }
                        if register.abandon {
                            register.deregister_started = true;
                            let status = unsafe { DnsServiceDeRegister(&*register.request, null_mut()) };
                            if !request_started(status) {
                                warn!("DnsServiceDeRegister failed with status {status}; keeping the request alive");
                            }
                        }
                        keep = true;
                    } else {
                        if status != ERROR_CANCELLED {
                            warn!("native registration {fullname} ({family:?}) completed with status {status}");
                        }
                        if let Some(registration) = self
                            .registrations
                            .get_mut(&fullname)
                            .filter(|registration| registration.id == registration_id)
                        {
                            registration.families.retain(|entry| *entry != id);
                        }
                        self.remove_failed_registration(registration_id);
                    }
                } else {
                    // Deregistration completion: the request and its instance
                    // can be reclaimed. The registration was already removed
                    // or replaced before deregistering.
                    if status != ERROR_SUCCESS && status != ERROR_CANCELLED {
                        warn!("native deregistration {fullname} ({family:?}) completed with status {status}");
                    }
                    if let Some(registration) = self
                        .registrations
                        .get_mut(&fullname)
                        .filter(|registration| registration.id == registration_id)
                    {
                        registration.families.retain(|entry| *entry != id);
                    }
                }
                if keep {
                    self.pending.insert(id, pending);
                }
            }
            Callback::Resolve { status, resolved, .. } => {
                let ContextKind::Resolve { fullname, family, ttl } = context.kind.clone() else {
                    unreachable!()
                };
                let key = (fullname.clone(), family);
                if status != ERROR_SUCCESS {
                    // A cancellation completion is still expected after a
                    // successful cancel; any other error may be the last one.
                    let cancelling = self
                        .pending
                        .get(&id)
                        .is_some_and(|pending| matches!(&pending.state, OperationState::Resolve(resolve) if resolve.cancel_requested));
                    if !cancelling || status == ERROR_CANCELLED {
                        self.pending.remove(&id);
                    }
                    if self.pending_resolves.get(&key) == Some(&id) {
                        self.pending_resolves.remove(&key);
                    }
                    if status != ERROR_CANCELLED {
                        debug!("native resolve for {fullname} completed with status {status}");
                    }
                    return;
                }
                if self.disabled.load(Ordering::Acquire) {
                    return;
                }
                let Some(resolved) = resolved else { return };
                if self.pending_resolves.get(&key) != Some(&id) {
                    // A late result from a cancelled resolve, or after the
                    // PTR was removed, must not resurrect the service.
                    return;
                }
                // The result set has been delivered: release the key so a
                // later browse refresh can resolve again, and end this
                // operation. Its cancellation completion reclaims the
                // context; further results are ignored by operation id.
                self.pending_resolves.remove(&key);
                self.cancel_resolve(id);
                if !admit_resolved_instance(family, context.expected_index, resolved.index, &resolved.addresses, self.btype) {
                    debug!("dropping native resolve {fullname} outside per-family IFLIST");
                    return;
                }
                let (Some(actual_fullname), Some(hostname)) = (resolved.fullname, resolved.hostname) else {
                    return;
                };
                if !actual_fullname.eq_ignore_ascii_case(&fullname) {
                    debug!("dropping renamed native resolve {actual_fullname}");
                    return;
                }
                let snapshot = self.snapshot.lock().unwrap().clone();
                match meta_from_service_parts(
                    snapshot.name.clone(),
                    &actual_fullname,
                    &hostname,
                    resolved.port,
                    resolved.addresses,
                    resolved.properties,
                    self.btype,
                    &snapshot,
                ) {
                    Ok(meta) => {
                        self.observed.lock().unwrap().insert(
                            fullname,
                            NativeObserved {
                                meta: meta.clone(),
                                expires_at: Instant::now() + Duration::from_secs(ttl.max(1) as u64),
                            },
                        );
                        let _ = self.event_tx.send(BackendEvent::Resolved(meta));
                    }
                    Err(err) => debug!("dropping invalid native resolve {fullname}: {err}"),
                }
            }
            Callback::Browse { status, records, .. } => {
                let ContextKind::Browse { service_type, family } = context.kind.clone() else {
                    unreachable!()
                };
                if status != ERROR_SUCCESS {
                    // A cancellation completion is still expected after a
                    // successful cancel; any other error may be the last one.
                    let cancelling = self
                        .pending
                        .get(&id)
                        .is_some_and(|pending| matches!(&pending.state, OperationState::Browse(browser) if browser.cancel_requested));
                    if !cancelling || status == ERROR_CANCELLED {
                        self.pending.remove(&id);
                        self.browsers.remove(&(service_type.clone(), family));
                    }
                    if status != ERROR_CANCELLED {
                        warn!("native browse for {service_type} completed with status {status}");
                    }
                    return;
                }
                if self.disabled.load(Ordering::Acquire) {
                    return;
                }
                for record in records {
                    if !split_fullname(&record.target)
                        .map(|(_, service)| {
                            service
                                .trim_end_matches('.')
                                .eq_ignore_ascii_case(record.service_type.trim_end_matches('.'))
                        })
                        .unwrap_or(false)
                    {
                        debug!("dropping DNS-SD PTR with mismatched service type");
                        continue;
                    }
                    if record.ttl == 0 {
                        self.cancel_resolves(&record.target, family);
                        self.observed.lock().unwrap().remove(&record.target);
                        let _ = self.event_tx.send(BackendEvent::Removed {
                            service_type: record.service_type,
                            fullname: record.target,
                        });
                    } else if let Err(err) = self.start_resolve(&record, family) {
                        debug!("native resolve start failed for {}: {err}", record.target);
                    }
                }
            }
        }
    }

    fn remove_failed_registration(&mut self, registration_id: u64) {
        let Some(fullname) = self
            .registrations
            .iter()
            .find_map(|(fullname, registration)| (registration.id == registration_id).then(|| fullname.clone()))
        else {
            return;
        };
        let registration = self.registrations.remove(&fullname).unwrap();
        mark_status(&registration.token, RegistrationStatus::Failed);
        // One failed family invalidates the whole dual-stack registration;
        // never leave a partially scoped advertisement running.
        self.deactivate_families(&registration.families);
        let _ = self.event_tx.send(BackendEvent::Removed {
            service_type: registration.meta.service_type,
            fullname: registration.meta.fullname,
        });
    }

    fn expire_observed(&mut self, now: Instant) {
        let expired = self
            .observed
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, observed)| observed.expires_at <= now)
            .map(|(fullname, observed)| (fullname.clone(), observed.meta.service_type.clone()))
            .collect::<Vec<_>>();
        for (fullname, service_type) in expired {
            self.observed.lock().unwrap().remove(&fullname);
            let _ = self
                .event_tx
                .send(BackendEvent::Removed { service_type, fullname });
        }
    }

    fn reconcile(&mut self) -> io::Result<()> {
        let selector = self.snapshot.lock().unwrap().selector.clone();
        let next = InterfaceSnapshot::resolve(&selector, self.btype)?;
        let previous = self.snapshot.lock().unwrap().clone();
        if !previous.same_adapter(&next) {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "adapter identity or per-family index changed",
            ));
        }
        *self.snapshot.lock().unwrap() = next.clone();
        let keys = self.registrations.keys().cloned().collect::<Vec<_>>();
        for fullname in keys {
            let registration = self
                .registrations
                .get(&fullname)
                .unwrap()
                .clone_for_reconcile();
            let mut meta = registration.meta.clone();
            let mut changed = false;
            if registration.auto_ips {
                let plans = plan_registration(&next, &[], self.btype)?;
                let addresses = plans
                    .into_iter()
                    .flat_map(|plan| plan.addresses)
                    .collect::<Vec<_>>();
                if addresses != meta.ips {
                    meta.ips = addresses;
                    changed = true;
                }
            } else if plan_registration(&next, &meta.ips, self.btype).is_err() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    "explicit registration address disappeared",
                ));
            }
            if changed {
                meta.addrs = meta
                    .ips
                    .iter()
                    .map(|ip| next.scoped_addr(*ip, meta.port))
                    .collect::<io::Result<Vec<_>>>()?;
                let old = self.registrations.remove(&fullname).unwrap();
                let token = old.token.clone();
                self.deactivate_families(&old.families);
                mark_status(&token, RegistrationStatus::Pending);
                if let Err(err) = self.register_with_token(meta, token.clone(), registration.auto_ips) {
                    mark_status(&token, RegistrationStatus::Failed);
                    return Err(err);
                }
                let meta = self.registrations.get(&fullname).unwrap().meta.clone();
                let _ = self.event_tx.send(BackendEvent::Resolved(meta));
            }
        }
        Ok(())
    }

    fn register_with_token(&mut self, meta: BonjourMeta, token: RegistrationToken, auto_ips: bool) -> io::Result<()> {
        self.start_registration(meta, token, auto_ips).map(|_| ())
    }

    fn disable(&mut self) {
        if self.disabled.swap(true, Ordering::AcqRel) {
            return;
        }
        let registrations = std::mem::take(&mut self.registrations);
        for registration in registrations.into_values() {
            mark_status(&registration.token, RegistrationStatus::Closed);
            self.deactivate_families(&registration.families);
            let _ = self.event_tx.send(BackendEvent::Removed {
                service_type: registration.meta.service_type,
                fullname: registration.meta.fullname,
            });
        }
        let browsers = self.browsers.drain().collect::<Vec<_>>();
        for ((service_type, family), browser) in browsers {
            self.cancel_browser(browser.id);
            debug!("cancelled native {family:?} browser for {service_type}");
        }
        let resolve_ids = self
            .pending
            .iter()
            .filter_map(|(id, pending)| matches!(pending.context.kind, ContextKind::Resolve { .. }).then_some(*id))
            .collect::<Vec<_>>();
        for id in resolve_ids {
            self.cancel_resolve(id);
        }
        self.pending_resolves.clear();
        let observed = std::mem::take(&mut *self.observed.lock().unwrap());
        for observed in observed.into_values() {
            let _ = self.event_tx.send(BackendEvent::Removed {
                service_type: observed.meta.service_type,
                fullname: observed.meta.fullname,
            });
        }
    }
}

impl NativeRegistration {
    fn clone_for_reconcile(&self) -> NativeRegistration {
        NativeRegistration {
            id: self.id,
            meta: self.meta.clone(),
            token: self.token.clone(),
            auto_ips: self.auto_ips,
            families: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interface::AdapterRecord;
    use std::sync::atomic::AtomicBool;

    fn synthetic_meta() -> BonjourMeta {
        BonjourMeta {
            iface: "Ethernet".into(),
            hostname: "synthetic.local.".into(),
            port: 7000,
            ips: vec!["192.0.2.10".parse().unwrap()],
            addrs: vec!["192.0.2.10:7000".parse().unwrap()],
            txt: HashMap::from([("id".into(), "offline".into())]),
            service_type: "_test._tcp.local.".into(),
            instance_name: "Synthetic".into(),
            fullname: "Synthetic._test._tcp.local.".into(),
        }
    }

    fn synthetic_snapshot() -> InterfaceSnapshot {
        InterfaceSnapshot::from_records(
            "Ethernet",
            BonjourType::Ipv6AndIpv4,
            vec![
                AdapterRecord {
                    name: "Ethernet".into(),
                    adapter_id: Some("adapter-a".into()),
                    index: Some(7),
                    ip: "192.0.2.10".parse().unwrap(),
                    up: true,
                },
                AdapterRecord {
                    name: "Ethernet".into(),
                    adapter_id: Some("adapter-a".into()),
                    index: Some(9),
                    ip: "fe80::10".parse().unwrap(),
                    up: true,
                },
            ],
        )
        .unwrap()
    }

    fn synthetic_worker() -> (NativeWorker, mpsc::Receiver<Callback>) {
        let (event_tx, _) = broadcast::channel(8);
        let (callback_tx, callback_rx) = mpsc::channel();
        let worker = NativeWorker {
            btype: BonjourType::Ipv4,
            disabled: Arc::new(AtomicBool::new(false)),
            snapshot: Arc::new(Mutex::new(synthetic_snapshot())),
            observed: Arc::new(Mutex::new(HashMap::new())),
            event_tx,
            callback_tx,
            registrations: HashMap::new(),
            browsers: HashMap::new(),
            pending_resolves: HashMap::new(),
            pending: HashMap::new(),
            next_id: 1,
            shutting_down: false,
        };
        (worker, callback_rx)
    }

    #[test]
    fn browse_context_survives_multiple_results_and_reclaims_on_terminal() {
        let (mut worker, callbacks) = synthetic_worker();
        let service_type = "_test._tcp.local.";
        let key = (service_type.to_string(), MulticastFamily::Ipv4);
        let mut query_name = wide(service_type).unwrap().into_boxed_slice();
        let id = worker.allocate_pending(
            ContextKind::Browse {
                service_type: service_type.to_string(),
                family: MulticastFamily::Ipv4,
            },
            7,
            |_, raw| {
                let request = Box::new(DNS_SERVICE_BROWSE_REQUEST {
                    Version: DNS_QUERY_REQUEST_VERSION1,
                    InterfaceIndex: 7,
                    QueryName: query_name.as_mut_ptr(),
                    Anonymous: windows_sys::Win32::NetworkManagement::Dns::DNS_SERVICE_BROWSE_REQUEST_0 {
                        pBrowseCallback: Some(browse_callback),
                    },
                    pQueryContext: raw,
                });
                OperationState::Browse(Browser {
                    _query_name: query_name,
                    request,
                    cancel: Box::new(unsafe { std::mem::zeroed() }),
                    cancel_requested: false,
                })
            },
        );
        worker.browsers.insert(key.clone(), BrowserHandle { id });
        let raw = context_raw(&worker.pending[&id].context);
        let weak = Arc::downgrade(&worker.pending[&id].context);

        for _ in 0..2 {
            unsafe { browse_callback(ERROR_SUCCESS, raw, null()) };
            let callback = callbacks.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(callback.id(), id);
            worker.on_callback(callback);
            assert!(worker.pending.contains_key(&id));
            assert!(worker.browsers.contains_key(&key));
            assert!(weak.upgrade().is_some());
        }

        unsafe { browse_callback(ERROR_CANCELLED, raw, null()) };
        let callback = callbacks.recv_timeout(Duration::from_secs(1)).unwrap();
        worker.on_callback(callback);
        assert!(!worker.pending.contains_key(&id));
        assert!(!worker.browsers.contains_key(&key));
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn stale_callback_cannot_remove_replacement_registration() {
        let (mut worker, _) = synthetic_worker();
        let meta = synthetic_meta();
        worker.registrations.insert(
            meta.fullname.clone(),
            NativeRegistration {
                id: 2,
                meta: meta.clone(),
                token: crate::backend::registration_token(RegistrationStatus::Active),
                auto_ips: false,
                families: Vec::new(),
            },
        );
        worker.remove_failed_registration(1);
        assert!(worker.registrations.contains_key(&meta.fullname));
    }

    #[test]
    fn dnsapi_ipv4_byte_order_round_trips_loopback_and_mixed_addresses() {
        for (address, dnsapi) in [("127.0.0.1", 0x7f00_0001), ("192.168.13.42", 0xc0a8_0d2a)] {
            let address: Ipv4Addr = address.parse().unwrap();
            assert_eq!(ipv4_to_dnsapi(address), dnsapi);
            assert_eq!(ipv4_from_dnsapi(dnsapi), address);

            let plan = NativeFamilyPlan {
                family: MulticastFamily::Ipv4,
                index: 7,
                addresses: vec![IpAddr::V4(address)],
            };
            let instance = construct_instance(&synthetic_meta(), &plan).unwrap();
            let value = instance.get();
            assert_eq!(unsafe { *value.ip4Address }, dnsapi);
            assert_eq!(instance_addresses(value), plan.addresses);
        }
    }

    #[test]
    fn dnsapi_metadata_and_raii_without_registration() {
        let snapshot = synthetic_snapshot();
        for plan in plan_registration(&snapshot, &[], BonjourType::Ipv6AndIpv4).unwrap() {
            for _ in 0..20 {
                let instance = construct_instance(&synthetic_meta(), &plan).unwrap();
                let value = instance.get();
                assert_eq!(value.dwInterfaceIndex, plan.index);
                assert_eq!(value.wPort, 7000);
                assert_eq!(value.dwPropertyCount, 1);
                assert_eq!(instance_addresses(value), plan.addresses);
                assert_eq!(instance_properties(value).get("id").map(String::as_str), Some("offline"));
            }
        }
        let mut wildcard = plan_registration(&snapshot, &[], BonjourType::Ipv4)
            .unwrap()
            .remove(0);
        wildcard.index = 0;
        assert!(construct_instance(&synthetic_meta(), &wildcard).is_err());
    }
}
