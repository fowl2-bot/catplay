use catplay_util::{AbortOnDropHandle, spawn, spawn_blocking};
use dbus::arg::RefArg;
use dbus::channel::MatchingReceiver;
use dbus::message::MatchRule;
use dbus::nonblock::{Proxy, SyncConnection};
use dbus_crossroads::Crossroads;
use log::{debug, info};
use macaddr::MacAddr6;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{
    BluetoothBackend, BluezIapConnectionHandler, BluezPinAgent, BluezPinAgentStore, IAP_CHANNEL, IAP_CLIENT_UUID, IAP_SERVER_UUID,
    IAP_V2_UUID, IapConnection, IapProfile, PairingRequest, generate_iap2_sdp,
    iap2::{clear_local_disconnect, mark_local_disconnect, take_outbound_admission_refused},
    metrics::ConnectAttemptGuard,
    register_iap_profile_interface, register_pin_agent_interface,
};

pub type BluezValue = dbus::arg::Variant<Box<dyn RefArg + 'static>>;

type ManagedObjects = HashMap<dbus::Path<'static>, HashMap<String, HashMap<String, BluezValue>>>;

/// One bonded device as BlueZ reports it. The name is the remote's own alias
/// and must never be logged.
#[derive(Clone, PartialEq, Eq)]
pub struct PairedDevice {
    pub addr: MacAddr6,
    pub name: Option<String>,
    pub connected: bool,
}

impl std::fmt::Debug for PairedDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairedDevice").field("connected", &self.connected).finish_non_exhaustive()
    }
}

fn prop_bool(props: &HashMap<String, BluezValue>, key: &str) -> bool {
    props
        .get(key)
        .is_some_and(|v| v.0.as_i64().unwrap_or(0) != 0 || v.0.as_u64().unwrap_or(0) != 0)
}

fn prop_str(props: &HashMap<String, BluezValue>, key: &str) -> Option<String> {
    props.get(key)?.0.as_str().map(ToString::to_string)
}

fn parse_paired_devices(adapter: &str, objects: &ManagedObjects) -> Vec<PairedDevice> {
    let prefix = format!("/org/bluez/{adapter}/dev_");
    let mut out: Vec<PairedDevice> = objects
        .iter()
        .filter_map(|(path, interfaces)| {
            let rest = path.strip_prefix(&prefix)?;
            let addr: MacAddr6 = rest.replace('_', ":").parse().ok()?;
            let props = interfaces.get("org.bluez.Device1")?;
            prop_bool(props, "Paired").then(|| PairedDevice {
                addr,
                name: prop_str(props, "Alias").or_else(|| prop_str(props, "Name")),
                connected: prop_bool(props, "Connected"),
            })
        })
        .collect();
    out.sort_by_key(|d| d.addr.into_array());
    out
}

#[cfg(test)]
mod paired_device_tests {
    use super::*;

    fn props(pairs: &[(&str, Box<dyn RefArg>)]) -> HashMap<String, BluezValue> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), dbus::arg::Variant(v.box_clone())))
            .collect()
    }

    #[test]
    fn lists_only_paired_devices_of_the_adapter() {
        let mut objects = ManagedObjects::new();
        let mut add = |path: &str, p: HashMap<String, BluezValue>| {
            objects.insert(dbus::Path::new(path.to_string()).unwrap(), HashMap::from([("org.bluez.Device1".to_string(), p)]));
        };
        add(
            "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_01",
            props(&[("Paired", Box::new(true)), ("Connected", Box::new(true)), ("Alias", Box::new("Ann".to_string()))]),
        );
        add(
            "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_02",
            props(&[("Paired", Box::new(true)), ("Name", Box::new("Bo".to_string()))]),
        );
        add("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_03", props(&[("Paired", Box::new(false))]));
        add("/org/bluez/hci1/dev_AA_BB_CC_DD_EE_04", props(&[("Paired", Box::new(true))]));
        add("/org/bluez/hci0/dev_not_a_mac", props(&[("Paired", Box::new(true))]));
        let found = parse_paired_devices("hci0", &objects);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].addr.to_string(), "AA:BB:CC:DD:EE:01");
        assert_eq!(found[0].name.as_deref(), Some("Ann"));
        assert!(found[0].connected);
        assert_eq!(found[1].name.as_deref(), Some("Bo"));
        assert!(!found[1].connected);
        assert!(!format!("{:?}", found[0]).contains("Ann"), "name must not appear in Debug");
    }
}



struct DbusConnection {
    conn: Arc<SyncConnection>,
    resource_task: AbortOnDropHandle<()>,
    registration: Option<(Arc<AtomicU32>, u32)>,
}

impl DbusConnection {
    fn _new() -> BluezResult<Self> {
        let (resource, conn) = dbus_tokio::connection::new_system_sync()?;
        let resource_task = spawn(async move {
            let _ = resource.await;
        });

        Ok(Self {
            conn,
            resource_task,
            registration: None,
        })
    }

    async fn new_async(registration: Option<(Arc<AtomicU32>, u32)>) -> BluezResult<Self> {
        let (resource, conn) = spawn_blocking(dbus_tokio::connection::new_system_sync)
            .await
            .map_err(|err| BluezError::Task(err.to_string()))??;
        // BlueZ may die/restart without invoking Profile1.Release or
        // Agent1.Release. Retire the matching registration generation when
        // the D-Bus resource ends; never clear a newer registration.
        let on_disconnect = registration.clone();
        let resource_task = spawn(async move {
            let _ = resource.await;
            if let Some((state, token)) = on_disconnect {
                retire_registration(&state, token);
            }
        });

        if let Some((state, token)) = registration.as_ref() {
            // A restarted bluetoothd can keep the system bus connection alive
            // while losing all registered Profile1/Agent1 objects. Monitor the
            // BlueZ well-known-name owner, not only D-Bus transport closure.
            let owner_rule = MatchRule::new_signal("org.freedesktop.DBus", "NameOwnerChanged");
            conn.add_match_no_cb(&owner_rule.match_str()).await?;
            let state = state.clone();
            let token = *token;
            conn.start_receive(
                owner_rule,
                Box::new(move |msg, _| {
                    if let Ok((name, old_owner, new_owner)) = msg.read3::<String, String, String>()
                        && bluez_owner_changed(&name, &old_owner, &new_owner)
                    {
                        retire_registration(&state, token);
                    }
                    true
                }),
            );
        }

        Ok(Self {
            conn,
            resource_task,
            registration,
        })
    }
}

fn bluez_owner_changed(name: &str, old_owner: &str, new_owner: &str) -> bool {
    name == "org.bluez" && !old_owner.is_empty() && old_owner != new_owner
}

fn retire_registration(state: &AtomicU32, token: u32) {
    let _ = state.compare_exchange(token, 0, Ordering::AcqRel, Ordering::Acquire);
}

impl Drop for DbusConnection {
    fn drop(&mut self) {
        if let Some((state, token)) = &self.registration {
            retire_registration(state, *token);
        }
    }
}

pub struct BluezManager {
    agent_conn: Option<DbusConnection>,
    agent_store: Option<BluezPinAgentStore>,
    agent_registred: Arc<AtomicU32>,

    iap2_conn: Option<DbusConnection>,
    iap2_registered: Arc<AtomicU32>,
    iap2_dispatch: Arc<Mutex<()>>,
}

#[derive(thiserror::Error, Debug)]
pub enum BluezError {
    #[error("BlueZ DBus error: {0}")]
    Dbus(#[from] dbus::Error),
    #[error("BlueZ DBus path error: {0}")]
    Path(String),
    #[error("BlueZ DBus value error: {0}")]
    Value(String),
    #[error("BlueZ async task error: {0}")]
    Task(String),
}
pub type BluezResult<T> = Result<T, BluezError>;

pub(crate) fn bluez_parse_path(path: &str) -> Option<(String, String)> {
    // "/org/bluez/hci0/dev_AA:BB:CC:DD:EE:FF"
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    if parts.len() < 3 {
        return None;
    }

    let iface = parts[2]; // "hci0"
    let dev = parts.get(3)?;

    if !dev.starts_with("dev_") {
        return None;
    }
    let raw_mac = &dev[4..];
    let mac = raw_mac.replace('_', ":").to_lowercase();

    Some((iface.to_string(), mac))
}

/// A paging handle bound to the unique D-Bus profile owner and registration.
/// Never send a queued invitation through a fresh client connection.
#[derive(Clone)]
pub struct Iap2Pager {
    conn: Weak<SyncConnection>,
    registered: Arc<AtomicU32>,
    token: u32,
    dispatch: Arc<Mutex<()>>,
}

impl Iap2Pager {
    pub async fn connect(&self, adapter: &str, addr: &str, admit: impl FnOnce() -> bool) -> BluezResult<()> {
        let started = Instant::now();
        let (pending, attempt) = {
            let _dispatch = self.dispatch.lock().unwrap();
            if self.registered.load(Ordering::Acquire) != self.token || !admit() {
                return Err(BluezError::Task("iAP2 registration revoked".into()));
            }
            let conn = self
                .conn
                .upgrade()
                .ok_or_else(|| BluezError::Task("iAP2 profile owner closed".into()))?;
            let device_path = format!("/org/bluez/{}/dev_{}", adapter, addr.replace(':', "_"));
            let proxy = Proxy::new("org.bluez", device_path, Duration::from_secs(10), conn);
            // dbus::nonblock::Proxy::method_call dispatches synchronously
            // before returning its future. Serialize that with retirement.
            crate::iap2::clear_outbound_admission_refused(addr);
            let attempt = ConnectAttemptGuard::new(BluetoothBackend::Bluez, started, true);
            let pending: dbus::nonblock::MethodReply<()> =
                proxy.method_call("org.bluez.Device1", "ConnectProfile", (IAP_CLIENT_UUID.to_string(),));
            (pending, attempt)
        };
        let result = pending.await.map_err(BluezError::from);
        finish_outbound_connect(attempt, addr, result)
    }
}

fn finish_outbound_connect<T>(attempt: ConnectAttemptGuard, addr: &str, result: Result<T, BluezError>) -> Result<T, BluezError> {
    match result {
        Ok(value) => {
            let _ = addr.parse::<MacAddr6>().ok().is_some_and(take_outbound_admission_refused);
            attempt.finish(true);
            Ok(value)
        }
        Err(err) => {
            let admission_refused = addr.parse::<MacAddr6>().ok().is_some_and(take_outbound_admission_refused);
            attempt.finish(admission_refused);
            Err(err)
        }
    }
}

static TOKENS: AtomicU32 = AtomicU32::new(0);

impl Default for BluezManager {
    fn default() -> Self {
        Self::new()
    }
}

impl BluezManager {
    pub fn new() -> Self {
        Self {
            agent_conn: None,
            agent_store: None,
            agent_registred: Arc::new(AtomicU32::new(0)),

            iap2_conn: None,
            iap2_registered: Arc::new(AtomicU32::new(0)),
            iap2_dispatch: Arc::new(Mutex::new(())),
        }
    }

    fn variant<T: RefArg + 'static>(value: T) -> BluezValue {
        dbus::arg::Variant(Box::new(value))
    }

    async fn open_client_connection() -> BluezResult<DbusConnection> {
        DbusConnection::new_async(None).await
    }

    /// Returns false if iAP2 was not registered or was released by BlueZ since.
    pub fn is_iap2_active(&self) -> bool {
        self.iap2_registered.load(Ordering::Acquire) != 0
    }

    /// Returns false if pin agent is not registered or was released by BlueZ since.
    pub fn is_pin_agent_active(&self) -> bool {
        self.agent_registred.load(Ordering::Acquire) != 0
    }

    /// Resolve only the exact request that was displayed to the user.
    pub fn resolve_pairing_request(&self, expected: &PairingRequest, accept: bool) -> bool {
        self.is_pin_agent_active()
            && self
                .agent_store
                .as_ref()
                .is_some_and(|store| store.resolve_if_current(expected, accept))
    }

    /// Gets a copy of pending pairing request (if pin agent is active).
    ///
    /// Next calls will continue to return a copy of the same request, unless it's accepted or cancelled.
    pub fn get_pairing_request(&self) -> Option<PairingRequest> {
        let agent_store = self.agent_store.as_ref()?;
        agent_store.get_pending()
    }

    /// Restricts Just Works authorization to an explicit bounded policy.
    /// This does not affect numeric-comparison confirmation, which still
    /// requires explicit user resolution.
    pub fn set_just_works_gate(&self, gate: impl Fn(&str, &str) -> bool + Send + Sync + 'static) -> bool {
        let Some(agent_store) = self.agent_store.as_ref() else {
            return false;
        };
        agent_store.set_just_works_gate(gate);
        true
    }

    pub async fn register_iap2<F: Fn(IapConnection) -> bool + Send + Sync + 'static>(
        &mut self,
        // true if iPhone, false if Accessory
        server: bool,
        on_conn: F,
    ) -> BluezResult<()> {
        let server_path = "/org/bluez/iap_server";
        let client_path: &'static str = "/org/bluez/iap_client";

        let iap2_registered = self.iap2_registered.clone();
        let iap2_registered0 = iap2_registered.clone();

        let token = TOKENS.fetch_add(1, Ordering::Release) + 1; // at least 1
        let admitted = self.iap2_registered.clone();
        let on_conn: BluezIapConnectionHandler =
            Arc::new(move |connection| admitted.load(Ordering::Acquire) == token && on_conn(connection));

        let server_profile = IapProfile::new(false, server_path, on_conn.clone(), move || {
            debug!("Server profile released");
            let _ = iap2_registered.compare_exchange(token, 0, Ordering::Acquire, Ordering::Acquire);
        });

        let client_profile = IapProfile::new(true, client_path, on_conn, move || {
            debug!("Client profile released");
            let _ = iap2_registered0.compare_exchange(token, 0, Ordering::Acquire, Ordering::Acquire);
        });

        self.unregister_iap2();
        self.iap2_registered.store(token, Ordering::Release);

        let conn = DbusConnection::new_async(Some((self.iap2_registered.clone(), token)))
            .await
            .inspect_err(|_| self.unregister_iap2())?;

        let mut cr = Crossroads::new();
        register_iap_profile_interface(&mut cr, server_path, server_profile);
        register_iap_profile_interface(&mut cr, client_path, client_profile);

        conn.conn.start_receive(
            MatchRule::new_method_call(),
            Box::new(move |msg, c| {
                if let Err(err) = cr.handle_message(msg, c) {
                    debug!("Failed to handle Profile1 message: {err:?}");
                }
                true
            }),
        );

        let proxy = Proxy::new("org.bluez", "/org/bluez", Duration::from_secs(10), conn.conn.clone());

        let channel = IAP_CHANNEL;

        let sdp = generate_iap2_sdp(IAP_SERVER_UUID.to_string(), channel);
        debug!("Using iAP2 UUIDs: server={}, client={}", IAP_SERVER_UUID, IAP_CLIENT_UUID);
        debug!("Using iAP2 SDP: {}", sdp);

        let server_opts: HashMap<String, BluezValue> = HashMap::from([
            ("Role".into(), Self::variant("server".to_string())),
            ("Channel".into(), Self::variant(channel)),
            ("ServiceRecord".into(), Self::variant(sdp.clone())),
            ("RequireAuthentication".into(), Self::variant(true)),
            ("RequireAuthorization".into(), Self::variant(false)),
        ]);

        let (mut server_uuid, mut client_uuid) = (IAP_SERVER_UUID, IAP_CLIENT_UUID);
        if server {
            (server_uuid, client_uuid) = (client_uuid, server_uuid)
        }

        let server_path_obj = dbus::Path::new(server_path)
            .map_err(|e| BluezError::Path(e.to_string()))
            .inspect_err(|_| self.unregister_iap2())?;
        let client_path_obj = dbus::Path::new(client_path)
            .map_err(|e| BluezError::Path(e.to_string()))
            .inspect_err(|_| self.unregister_iap2())?;

        let register_server: Result<(), dbus::Error> = proxy
            .method_call(
                "org.bluez.ProfileManager1",
                "RegisterProfile",
                (server_path_obj, server_uuid.to_string(), server_opts),
            )
            .await;
        register_server.inspect_err(|_| self.unregister_iap2())?;

        // Client with AutoConnect
        let client_opts: HashMap<String, BluezValue> = HashMap::from([
            ("Role".into(), Self::variant("client".to_string())),
            ("AutoConnect".into(), Self::variant(true)),
        ]);

        let register_client: Result<(), dbus::Error> = proxy
            .method_call(
                "org.bluez.ProfileManager1",
                "RegisterProfile",
                (client_path_obj, client_uuid.to_string(), client_opts),
            )
            .await;
        register_client.inspect_err(|_| self.unregister_iap2())?;

        if server {
            let marker_path: &'static str = "/org/bluez/iap_v2";
            let marker_opts: HashMap<String, BluezValue> = HashMap::from([
                ("Role".into(), Self::variant("server".to_string())),
                ("Channel".into(), Self::variant(channel)),
                ("ServiceRecord".into(), Self::variant(sdp.clone())),
                ("RequireAuthentication".into(), Self::variant(true)),
                ("RequireAuthorization".into(), Self::variant(false)),
                ("Name".into(), Self::variant("Wireless iAP v2".to_string())),
            ]);

            let marker_path_obj = dbus::Path::new(marker_path)
                .map_err(|e| BluezError::Path(e.to_string()))
                .inspect_err(|_| self.unregister_iap2())?;
            let register_marker: Result<(), dbus::Error> = proxy
                .method_call(
                    "org.bluez.ProfileManager1",
                    "RegisterProfile",
                    (marker_path_obj, IAP_V2_UUID.to_string(), marker_opts),
                )
                .await;
            register_marker.inspect_err(|_| self.unregister_iap2())?;
        }

        self.iap2_conn = Some(conn);

        info!("Registered iAP2 protocol");
        Ok(())
    }

    pub fn iap2_pager(&self) -> Option<Iap2Pager> {
        let token = self.iap2_registered.load(Ordering::Acquire);
        let conn = self.iap2_conn.as_ref()?;
        (token != 0).then(|| Iap2Pager {
            conn: Arc::downgrade(&conn.conn),
            registered: self.iap2_registered.clone(),
            token,
            dispatch: self.iap2_dispatch.clone(),
        })
    }

    fn retire_iap2_owner(&mut self) -> Option<DbusConnection> {
        let _dispatch = self.iap2_dispatch.lock().unwrap();
        self.iap2_registered.store(0, Ordering::Release);
        self.iap2_conn.take()
    }

    pub fn unregister_iap2(&mut self) {
        debug!("Unregistering iAP2 protocol");
        self.retire_iap2_owner();
    }

    /// Explicitly remove the old profiles on their owner connection. Calls
    /// already sent by the pager precede this barrier on that same connection.
    /// BlueZ 5.86 removes the profile's outstanding IO and pending callbacks.
    pub async fn unregister_iap2_and_wait(&mut self) {
        let Some(conn) = self.retire_iap2_owner() else {
            return;
        };
        let proxy = Proxy::new("org.bluez", "/org/bluez", Duration::from_secs(2), conn.conn.clone());
        let client = proxy.method_call::<(), _, _, _>(
            "org.bluez.ProfileManager1",
            "UnregisterProfile",
            (dbus::Path::from("/org/bluez/iap_client"),),
        );
        let server = proxy.method_call::<(), _, _, _>(
            "org.bluez.ProfileManager1",
            "UnregisterProfile",
            (dbus::Path::from("/org/bluez/iap_server"),),
        );
        let marker = proxy.method_call::<(), _, _, _>(
            "org.bluez.ProfileManager1",
            "UnregisterProfile",
            (dbus::Path::from("/org/bluez/iap_v2"),),
        );
        let (client, server, _marker) = tokio::join!(client, server, marker);
        if client.is_err() || server.is_err() {
            debug!("Profile unregister did not acknowledge; closing revoked unique owner: {client:?}, {server:?}");
        }
        // Unique owner disconnect is the fallback. Callback admission was
        // already revoked before awaiting this best-effort remote barrier.
    }

    /// Pings device to connect to iAP2 profile (as an accessory pinging an iPhone)
    pub async fn iap2_connect(&self, adapter: &str, addr: &str) -> BluezResult<()> {
        let started = Instant::now();
        let conn = Self::open_client_connection().await?;

        let device_path = format!("/org/bluez/{}/dev_{}", adapter, addr.replace(':', "_"));
        let proxy = Proxy::new("org.bluez", device_path, Duration::from_secs(10), conn.conn.clone());
        crate::iap2::clear_outbound_admission_refused(addr);
        let attempt = ConnectAttemptGuard::new(BluetoothBackend::Bluez, started, true);
        let connect_profile: Result<(), dbus::Error> = proxy
            .method_call("org.bluez.Device1", "ConnectProfile", (IAP_CLIENT_UUID.to_string(),))
            .await;
        finish_outbound_connect(attempt, addr, connect_profile.map_err(BluezError::from))
    }

    pub async fn register_pin_agent(&mut self) -> BluezResult<()> {
        self.agent_conn = None;
        self.agent_store = None;

        let token = TOKENS.fetch_add(1, Ordering::Release) + 1;

        let pin_agent_registred = self.agent_registred.clone();
        let (agent, agent_store) = BluezPinAgent::new(move || {
            let _ = pin_agent_registred.compare_exchange(token, 0, Ordering::Acquire, Ordering::Acquire);
        });

        let agent_path = "/org/bluez/Agent";
        self.agent_registred.store(token, Ordering::Release);

        let conn = DbusConnection::new_async(Some((self.agent_registred.clone(), token)))
            .await
            .inspect_err(|_| self.unregister_pin_agent())?;

        let mut cr = Crossroads::new();
        cr.set_async_support(Some((
            conn.conn.clone(),
            Box::new(|fut| {
                tokio::spawn(fut);
            }),
        )));
        register_pin_agent_interface(&mut cr, agent_path, agent);

        conn.conn.start_receive(
            MatchRule::new_method_call(),
            Box::new(move |msg, c| {
                if let Err(err) = cr.handle_message(msg, c) {
                    debug!("Failed to handle Agent1 message: {err:?}");
                }
                true
            }),
        );

        // Register BlueZ agent
        let proxy = Proxy::new("org.bluez", "/org/bluez", Duration::from_secs(10), conn.conn.clone());

        let agent_path_obj = dbus::Path::new(agent_path)
            .map_err(|e| BluezError::Path(e.to_string()))
            .inspect_err(|_| self.unregister_pin_agent())?;

        let register_agent: Result<(), dbus::Error> = proxy
            .method_call(
                "org.bluez.AgentManager1",
                "RegisterAgent",
                (agent_path_obj.clone(), "KeyboardDisplay".to_string()),
            )
            .await;
        register_agent.inspect_err(|_| self.unregister_pin_agent())?;

        let default_agent: Result<(), dbus::Error> = proxy
            .method_call("org.bluez.AgentManager1", "RequestDefaultAgent", (agent_path_obj,))
            .await;
        default_agent.inspect_err(|_| self.unregister_pin_agent())?;

        self.agent_store = Some(agent_store);
        self.agent_conn = Some(conn);

        info!("Registered PIN agent");
        Ok(())
    }

    pub fn unregister_pin_agent(&mut self) {
        info!("Unregistered PIN agent");
        self.agent_conn = None; // Just drop the D-BUS conn
        self.agent_store = None;
        self.agent_registred.store(0, Ordering::Release);
    }

    pub async fn set_adapter_prop(&self, adapter: &str, key: &str, val: BluezValue) -> BluezResult<()> {
        let conn = Self::open_client_connection().await?;

        let proxy = Proxy::new(
            "org.bluez",
            "/org/bluez/".to_string() + adapter,
            Duration::from_secs(10),
            conn.conn.clone(),
        );

        let set_prop: Result<(), dbus::Error> = proxy
            .method_call(
                "org.freedesktop.DBus.Properties",
                "Set",
                ("org.bluez.Adapter1", key.to_string(), val),
            )
            .await;

        set_prop?;

        debug!("Set adapter prop key={}", key);
        Ok(())
    }

    pub async fn get_adapter_prop(&self, adapter: &str, key: &str) -> BluezResult<BluezValue> {
        let conn = Self::open_client_connection().await?;

        let proxy = Proxy::new(
            "org.bluez",
            "/org/bluez/".to_string() + adapter,
            Duration::from_secs(10),
            conn.conn.clone(),
        );

        let value: Result<(BluezValue,), dbus::Error> = proxy
            .method_call("org.freedesktop.DBus.Properties", "Get", ("org.bluez.Adapter1", key.to_string()))
            .await;

        let (value,) = value?;

        Ok(value)
    }

    pub async fn get_address(&self, adapter: &str) -> BluezResult<String> {
        let val = self.get_adapter_prop(adapter, "Address").await?;
        let s = val
            .0
            .as_str()
            .ok_or_else(|| BluezError::Value("Address is not a string".to_string()))?;

        Ok(s.into())
    }

    pub async fn set_powered(&self, adapter: &str, powered: bool) -> BluezResult<()> {
        self.set_adapter_prop(adapter, "Powered", Self::variant(powered))
            .await
    }

    pub async fn set_pairable(&self, adapter: &str, pairable: bool) -> BluezResult<()> {
        self.set_adapter_prop(adapter, "Pairable", Self::variant(pairable))
            .await
    }

    pub async fn set_discoverable(&self, adapter: &str, discoverable: bool) -> BluezResult<()> {
        self.set_adapter_prop(adapter, "Discoverable", Self::variant(discoverable))
            .await?;
        self.set_adapter_prop(adapter, "DiscoverableTimeout", Self::variant(0u32))
            .await
    }

    pub async fn set_alias(&self, adapter: &str, alias: &str) -> BluezResult<()> {
        self.set_adapter_prop(adapter, "Alias", Self::variant(alias.to_string()))
            .await
    }

    pub async fn disconnect_peer(&self, adapter: &str, addr: MacAddr6) -> BluezResult<()> {
        let marked = mark_local_disconnect(addr);
        let result = async {
            let conn = Self::open_client_connection().await?;

            let device_path = format!("/org/bluez/{}/dev_{}", adapter, addr.to_string().replace(':', "_"));
            let proxy = Proxy::new("org.bluez", device_path, Duration::from_secs(10), conn.conn.clone());

            let disconnect: Result<(), dbus::Error> = proxy
                .method_call("org.bluez.Device1", "Disconnect", ())
                .await;

            already_disconnected_is_ok(disconnect)
        }
        .await;
        if result.is_err() {
            if let Some(id) = marked {
                clear_local_disconnect(addr, id);
            }
        }
        result
    }

    /// Removes a BlueZ device object and its stored bond state.
    /// This is a documented BlueZ Adapter1 API used for stale-bond recovery.
    pub async fn remove_device(&self, adapter: &str, addr: MacAddr6) -> BluezResult<()> {
        let conn = Self::open_client_connection().await?;
        let device_path = format!("/org/bluez/{}/dev_{}", adapter, addr.to_string().replace(':', "_"));
        let adapter_path = format!("/org/bluez/{adapter}");
        let proxy = Proxy::new("org.bluez", adapter_path, Duration::from_secs(10), conn.conn.clone());
        let path = dbus::Path::new(device_path).map_err(|e| BluezError::Path(e.to_string()))?;
        let remove: Result<(), dbus::Error> = proxy
            .method_call("org.bluez.Adapter1", "RemoveDevice", (path,))
            .await;
        remove?;
        Ok(())
    }

    async fn get_device_prop(&self, adapter: &str, addr: MacAddr6, key: &str) -> BluezResult<BluezValue> {
        let conn = Self::open_client_connection().await?;
        let device_path = format!("/org/bluez/{}/dev_{}", adapter, addr.to_string().replace(':', "_"));
        let proxy = Proxy::new("org.bluez", device_path, Duration::from_secs(10), conn.conn.clone());
        let (value,): (BluezValue,) = proxy
            .method_call("org.freedesktop.DBus.Properties", "Get", ("org.bluez.Device1", key.to_string()))
            .await?;
        Ok(value)
    }

    /// Every paired BlueZ device of one adapter, in no particular order.
    pub async fn paired_devices(&self, adapter: &str) -> BluezResult<Vec<PairedDevice>> {
        let conn = Self::open_client_connection().await?;
        let proxy = Proxy::new("org.bluez", "/", Duration::from_secs(10), conn.conn.clone());
        let (objects,): (ManagedObjects,) = proxy
            .method_call("org.freedesktop.DBus.ObjectManager", "GetManagedObjects", ())
            .await?;
        Ok(parse_paired_devices(adapter, &objects))
    }

    pub async fn is_device_paired(&self, adapter: &str, addr: MacAddr6) -> BluezResult<bool> {
        let value = self.get_device_prop(adapter, addr, "Paired").await?;
        Ok(value.0.as_i64().unwrap_or(0) != 0 || value.0.as_u64().unwrap_or(0) != 0)
    }

    pub async fn is_device_connected(&self, adapter: &str, addr: MacAddr6) -> BluezResult<bool> {
        let value = self.get_device_prop(adapter, addr, "Connected").await?;
        Ok(value.0.as_i64().unwrap_or(0) != 0 || value.0.as_u64().unwrap_or(0) != 0)
    }
}

/// A peer without a link is already where a disconnect would leave it.
fn already_disconnected_is_ok(result: Result<(), dbus::Error>) -> BluezResult<()> {
    match result {
        Err(err) if err.name() == Some("org.bluez.Error.NotConnected") => Ok(()),
        other => Ok(other?),
    }
}

#[cfg(test)]
mod disconnect_tests {
    use super::already_disconnected_is_ok;

    #[test]
    fn a_peer_without_a_link_counts_as_disconnected() {
        let not_connected = dbus::Error::new_custom("org.bluez.Error.NotConnected", "Not Connected");
        assert!(already_disconnected_is_ok(Err(not_connected)).is_ok());
        assert!(already_disconnected_is_ok(Ok(())).is_ok());
        let failed = dbus::Error::new_custom("org.bluez.Error.Failed", "boom");
        assert!(already_disconnected_is_ok(Err(failed)).is_err());
        let timeout = dbus::Error::new_custom("org.freedesktop.DBus.Error.NoReply", "timeout");
        assert!(already_disconnected_is_ok(Err(timeout)).is_err());
    }
}

#[cfg(test)]
mod registration_recovery_tests {
    use super::{AtomicU32, Ordering, bluez_owner_changed, retire_registration};

    #[test]
    fn bluez_service_loss_or_restart_invalidates_registration_only() {
        assert!(bluez_owner_changed("org.bluez", ":1.20", ""));
        assert!(bluez_owner_changed("org.bluez", ":1.20", ":1.24"));
        assert!(!bluez_owner_changed("org.bluez", "", ":1.24"));
        assert!(!bluez_owner_changed("org.bluez", ":1.24", ":1.24"));
        assert!(!bluez_owner_changed("org.other", ":1.20", ""));
    }

    #[test]
    fn bus_loss_invalidates_current_registration() {
        let registration = AtomicU32::new(10);
        retire_registration(&registration, 10);
        assert_eq!(registration.load(Ordering::Acquire), 0);
    }

    #[test]
    fn late_release_of_old_connection_does_not_invalidate_replacement() {
        let registration = AtomicU32::new(10);
        registration.store(11, Ordering::Release);
        retire_registration(&registration, 10);
        assert_eq!(registration.load(Ordering::Acquire), 11);
        retire_registration(&registration, 11);
        assert_eq!(registration.load(Ordering::Acquire), 0);
    }
}

#[cfg(test)]
mod pager_fence_tests {
    use super::*;
    use crate::backend_metrics;

    #[tokio::test]
    async fn stale_pager_and_unready_car_reject_before_bus_dispatch() {
        let _metrics = crate::metrics::lock_metrics_tests();
        let registered = Arc::new(AtomicU32::new(2));
        let pager = Iap2Pager {
            conn: Weak::new(),
            registered,
            token: 1,
            dispatch: Arc::new(Mutex::new(())),
        };
        let stale = pager
            .connect("hci0", "00:01:02:03:04:05", || true)
            .await
            .unwrap_err();
        assert!(stale.to_string().contains("registration revoked"));
        pager.registered.store(1, Ordering::Release);
        let unready = pager
            .connect("hci0", "00:01:02:03:04:05", || false)
            .await
            .unwrap_err();
        assert!(unready.to_string().contains("registration revoked"));
        let no_owner = pager
            .connect("hci0", "00:01:02:03:04:05", || true)
            .await
            .unwrap_err();
        assert!(no_owner.to_string().contains("owner closed"));
    }

    #[tokio::test]
    async fn pager_admission_refusal_is_not_counted_as_connect_failure() {
        let _metrics = crate::metrics::lock_metrics_tests();
        let pager = Iap2Pager {
            conn: Weak::new(),
            registered: Arc::new(AtomicU32::new(0)),
            token: 1,
            dispatch: Arc::new(Mutex::new(())),
        };
        let bluez_before = backend_metrics(BluetoothBackend::Bluez).snapshot();
        let kernel_before = backend_metrics(BluetoothBackend::Kernel).snapshot();

        let err = pager
            .connect("hci0", "00:01:02:03:04:05", || true)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("registration revoked"));

        assert_eq!(backend_metrics(BluetoothBackend::Bluez).snapshot(), bluez_before);
        assert_eq!(backend_metrics(BluetoothBackend::Kernel).snapshot(), kernel_before);
    }

    #[test]
    fn refused_outbound_admission_records_success_not_failure() {
        let _metrics = crate::metrics::lock_metrics_tests();
        let profile = crate::iap2::IapProfile::new(true, "/org/bluez/iap_client", Arc::new(|_| false), || {});
        let peer = MacAddr6::new(3, 0, 0, 0, 1, 1);
        let addr = peer.to_string();
        let bluez_before = backend_metrics(BluetoothBackend::Bluez).snapshot();
        let kernel_before = backend_metrics(BluetoothBackend::Kernel).snapshot();
        let attempt = ConnectAttemptGuard::new(BluetoothBackend::Bluez, Instant::now(), true);

        profile.record_connection_outcome(peer, false);
        let refused = finish_outbound_connect(attempt, &addr, Err::<(), _>(BluezError::Task("connection refused".into())));
        assert!(refused.is_err());

        let bluez = backend_metrics(BluetoothBackend::Bluez).snapshot();
        assert_eq!(bluez.connect_attempts, bluez_before.connect_attempts + 1);
        assert_eq!(bluez.connect_successes, bluez_before.connect_successes + 1);
        assert_eq!(bluez.connect_failures, bluez_before.connect_failures);
        assert_eq!(bluez.connect_latency_ms.count, bluez_before.connect_latency_ms.count + 1);
        assert_eq!(bluez.reconnect_attempts, bluez_before.reconnect_attempts + 1);
        assert_eq!(bluez.reconnect_successes, bluez_before.reconnect_successes + 1);
        assert_eq!(bluez.reconnect_failures, bluez_before.reconnect_failures);
        assert_eq!(backend_metrics(BluetoothBackend::Kernel).snapshot(), kernel_before);
    }

    #[test]
    fn accepted_outbound_connect_records_once() {
        let _metrics = crate::metrics::lock_metrics_tests();
        let profile = crate::iap2::IapProfile::new(true, "/org/bluez/iap_client", Arc::new(|_| true), || {});
        let peer = MacAddr6::new(3, 0, 0, 0, 1, 2);
        let addr = peer.to_string();
        let bluez_before = backend_metrics(BluetoothBackend::Bluez).snapshot();
        let kernel_before = backend_metrics(BluetoothBackend::Kernel).snapshot();
        let attempt = ConnectAttemptGuard::new(BluetoothBackend::Bluez, Instant::now(), true);

        profile.record_connection_outcome(peer, true);
        finish_outbound_connect(attempt, &addr, Ok(())).unwrap();

        let bluez = backend_metrics(BluetoothBackend::Bluez).snapshot();
        assert_eq!(bluez.connect_attempts, bluez_before.connect_attempts + 1);
        assert_eq!(bluez.connect_successes, bluez_before.connect_successes + 1);
        assert_eq!(bluez.connect_failures, bluez_before.connect_failures);
        assert_eq!(bluez.connect_latency_ms.count, bluez_before.connect_latency_ms.count + 1);
        assert_eq!(bluez.reconnect_successes, bluez_before.reconnect_successes + 1);
        assert_eq!(backend_metrics(BluetoothBackend::Kernel).snapshot(), kernel_before);
    }
}
