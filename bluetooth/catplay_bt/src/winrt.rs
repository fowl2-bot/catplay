//! Native Windows Classic Bluetooth. Pairing and radio policy are owned by
//! Windows. Stream sockets use the OS-assigned RFCOMM channel.
use std::{io, time::Duration};

use macaddr::MacAddr6;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
    sync::{mpsc, watch},
    time::timeout,
};
use windows::{
    Devices::{
        Bluetooth::{
            BluetoothAdapter, BluetoothCacheMode, BluetoothDevice, BluetoothError,
            Rfcomm::{RfcommServiceId, RfcommServiceProvider},
        },
        Enumeration::{
            DeviceInformation, DevicePairingKinds, DevicePairingProtectionLevel,
            DevicePairingRequestedEventArgs, DevicePairingResultStatus,
        },
        Radios::{Radio, RadioState},
    },
    Foundation::{
        AsyncActionCompletedHandler, AsyncOperationCompletedHandler,
        AsyncOperationWithProgressCompletedHandler, AsyncStatus, EventRegistrationToken,
        IAsyncAction, IAsyncOperation, IAsyncOperationWithProgress, TypedEventHandler,
    },
    Networking::Sockets::{
        SocketProtectionLevel, StreamSocket, StreamSocketListener,
        StreamSocketListenerConnectionReceivedEventArgs,
    },
    Storage::Streams::{DataReader, DataWriter, InputStreamOptions},
    core::{GUID, IInspectable},
};

use crate::windows_profile::{SDP_ATTRIBUTES, address_from_mac, mac_from_address, parse_host_name};

const DEADLINE: Duration = Duration::from_secs(15);
const PROTECTION: SocketProtectionLevel = SocketProtectionLevel::BluetoothEncryptionWithAuthentication;
const CHUNK: usize = 4096;

#[derive(Debug, thiserror::Error)]
pub enum WindowsBluetoothError {
    #[error("Windows Bluetooth uses the default adapter, got {0}")]
    InvalidAdapter(String),
    #[error("CATPLAY_BT_BACKEND must be winrt on Windows")]
    InvalidBackend,
    #[error("Windows has no default Bluetooth adapter")]
    NoAdapter,
    #[error("The default Windows adapter does not support Bluetooth Classic")]
    ClassicUnsupported,
    #[error("Windows Bluetooth radio is unavailable or off")]
    RadioUnavailable,
    #[error("Windows Bluetooth peer is unavailable or unpaired")]
    PeerUnavailable,
    #[error("Remote RFCOMM service is not present in SDP")]
    ServiceMissing,
    #[error("Remote RFCOMM service discovery failed with status {0:?}")]
    Discovery(BluetoothError),
    #[error("Windows Bluetooth {0} timed out")]
    TimedOut(&'static str),
    #[error("Windows Bluetooth {stage}: {source}")]
    WinRt {
        stage: &'static str,
        source: windows::core::Error,
    },
    #[error(transparent)]
    Io(#[from] io::Error),
}

trait At<T> {
    fn at(self, stage: &'static str) -> Result<T, WindowsBluetoothError>;
}

impl<T> At<T> for windows::core::Result<T> {
    fn at(self, stage: &'static str) -> Result<T, WindowsBluetoothError> {
        self.map_err(|source| WindowsBluetoothError::WinRt { stage, source })
    }
}

fn absent(error: &windows::core::Error) -> bool {
    // A successful nullable WinRT factory result projects as E_POINTER.
    error.code().0 as u32 == 0x80004003
}

fn canceled(stage: &'static str) -> WindowsBluetoothError {
    WindowsBluetoothError::WinRt {
        stage,
        source: windows::core::Error::from_hresult(windows::core::HRESULT(-2147023673i32)), // ERROR_CANCELLED
    }
}

async fn await_action(op: IAsyncAction, stage: &'static str) -> Result<(), WindowsBluetoothError> {
    if op.Status().at(stage)? == AsyncStatus::Started {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut tx = Some(tx);
        op.SetCompleted(&AsyncActionCompletedHandler::new(move |_op, _status| {
            if let Some(tx) = tx.take() {
                let _ = tx.send(());
            }
            Ok(())
        }))
        .at(stage)?;
        rx.await.map_err(|_| canceled(stage))?;
    }
    op.GetResults().at(stage)
}

async fn await_operation<T: windows::core::RuntimeType + 'static>(
    op: IAsyncOperation<T>,
    stage: &'static str,
) -> Result<T, WindowsBluetoothError> {
    if op.Status().at(stage)? == AsyncStatus::Started {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut tx = Some(tx);
        op.SetCompleted(&AsyncOperationCompletedHandler::new(move |_op, _status| {
            if let Some(tx) = tx.take() {
                let _ = tx.send(());
            }
            Ok(())
        }))
        .at(stage)?;
        rx.await.map_err(|_| canceled(stage))?;
    }
    op.GetResults().at(stage)
}

async fn await_operation_with_progress<T, P>(
    op: IAsyncOperationWithProgress<T, P>,
    stage: &'static str,
) -> Result<T, WindowsBluetoothError>
where
    T: windows::core::RuntimeType + 'static,
    P: windows::core::RuntimeType + 'static,
{
    if op.Status().at(stage)? == AsyncStatus::Started {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut tx = Some(tx);
        op.SetCompleted(&AsyncOperationWithProgressCompletedHandler::new(
            move |_op, _status| {
                if let Some(tx) = tx.take() {
                    let _ = tx.send(());
                }
                Ok(())
            },
        ))
        .at(stage)?;
        rx.await.map_err(|_| canceled(stage))?;
    }
    op.GetResults().at(stage)
}

async fn default_radio(adapter: &str) -> Result<(MacAddr6, Radio), WindowsBluetoothError> {
    match std::env::var("CATPLAY_BT_BACKEND") {
        Ok(value) if value == "winrt" => {}
        Err(std::env::VarError::NotPresent) => {}
        _ => return Err(WindowsBluetoothError::InvalidBackend),
    }
    // The existing wireless receiver defaults to hci0 on all platforms.
    if !matches!(adapter, "default" | "hci0") {
        return Err(WindowsBluetoothError::InvalidAdapter(adapter.into()));
    }
    let adapter = match await_operation(
        BluetoothAdapter::GetDefaultAsync().at("query default adapter")?,
        "query default adapter",
    )
    .await
    {
        Ok(adapter) => adapter,
        Err(WindowsBluetoothError::WinRt { source, stage }) if absent(&source) => {
            return Err(WindowsBluetoothError::NoAdapter);
        }
        Err(err) => return Err(err),
    };
    if !adapter.IsClassicSupported().at("query Classic support")? {
        return Err(WindowsBluetoothError::ClassicUnsupported);
    }
    let mac = mac_from_address(adapter.BluetoothAddress().at("query adapter address")?)?;
    let radio = match await_operation(adapter.GetRadioAsync().at("query radio")?, "query radio").await {
        Ok(radio) => radio,
        Err(WindowsBluetoothError::WinRt { source, .. }) if absent(&source) => {
            return Err(WindowsBluetoothError::RadioUnavailable);
        }
        Err(err) => return Err(err),
    };
    if radio.State().at("query radio state")? != RadioState::On {
        return Err(WindowsBluetoothError::RadioUnavailable);
    }
    Ok((mac, radio))
}

pub async fn windows_bluetooth_address(adapter: &str) -> Result<MacAddr6, WindowsBluetoothError> {
    let (mac, _) = timeout(DEADLINE, default_radio(adapter))
        .await
        .map_err(|_| WindowsBluetoothError::TimedOut("adapter query"))??;
    Ok(mac)
}

/// Owns the socket from its creation or acceptance, including during failed
/// connect or session cancellation.
pub struct WindowsRfcommStream(StreamSocket);

impl Drop for WindowsRfcommStream {
    fn drop(&mut self) {
        let _ = self.0.Close();
    }
}

impl WindowsRfcommStream {
    pub fn addresses(&self) -> Result<(MacAddr6, MacAddr6), WindowsBluetoothError> {
        let info = self.0.Information().at("read RFCOMM endpoint information")?;
        let peer = info.RemoteHostName().at("read RFCOMM peer")?.RawName().at("read RFCOMM peer address")?;
        let local = info
            .LocalAddress()
            .at("read RFCOMM local endpoint")?
            .RawName()
            .at("read RFCOMM local address")?;
        Ok((parse_host_name(&peer.to_string())?, parse_host_name(&local.to_string())?))
    }

    /// Connect the WinRT streams to the existing Tokio iAP2 byte-stream
    /// contract. The caller drives this future for the session's lifetime.
    pub async fn bridge(self, pipe: DuplexStream) -> Result<(), WindowsBluetoothError> {
        let reader =
            DataReader::CreateDataReader(&self.0.InputStream().at("open RFCOMM input")?)
                .at("create RFCOMM reader")?;
        reader
            .SetInputStreamOptions(InputStreamOptions::Partial)
            .at("enable partial RFCOMM reads")?;
        // IOutputStream is not marked Send/Sync in windows-rs 0.58, but WinRT
        // socket stream objects are agile and this bridge is driven by a single task.
        struct SendOutput(windows::Storage::Streams::IOutputStream);
        unsafe impl Send for SendOutput {}
        unsafe impl Sync for SendOutput {}
        impl std::ops::Deref for SendOutput {
            type Target = windows::Storage::Streams::IOutputStream;
            fn deref(&self) -> &Self::Target {
                &self.0
            }
        }
        let output = SendOutput(self.0.OutputStream().at("open RFCOMM output")?);
        let writer = DataWriter::new().at("create RFCOMM buffer writer")?;
        let (mut incoming, mut outgoing) = tokio::io::split(pipe);
        let download = async {
            let mut bytes = [0; CHUNK];
            loop {
                let load = reader.LoadAsync(CHUNK as u32).at("start RFCOMM read")?;
                let load: IAsyncOperation<u32> =
                    windows::core::Interface::cast(&load).at("start RFCOMM read")?;
                let n = await_operation(load, "read RFCOMM stream").await? as usize;
                if n == 0 {
                    outgoing.shutdown().await?;
                    return Ok::<_, WindowsBluetoothError>(());
                }
                reader.ReadBytes(&mut bytes[..n]).at("copy RFCOMM input")?;
                outgoing.write_all(&bytes[..n]).await?;
            }
        };
        let upload = async {
            let mut bytes = [0; CHUNK];
            loop {
                let n = incoming.read(&mut bytes).await?;
                if n == 0 {
                    return Ok(());
                }
                writer.WriteBytes(&bytes[..n]).at("buffer RFCOMM output")?;
                let write = {
                    let buffer = writer.DetachBuffer().at("detach RFCOMM output buffer")?;
                    output
                        .WriteAsync(&buffer)
                        .at("start RFCOMM write")?
                };
                let written = await_operation_with_progress(write, "write RFCOMM stream").await?;
                if written as usize != n {
                    return Err(io::Error::new(io::ErrorKind::WriteZero, "short WinRT RFCOMM write").into());
                }
            }
        };
        tokio::select! {
            result = download => result,
            result = upload => result,
        }
    }

    pub async fn connect(peer: MacAddr6, remote_uuid: GUID) -> Result<Self, WindowsBluetoothError> {
        timeout(DEADLINE, async {
            let device = match await_operation(
                BluetoothDevice::FromBluetoothAddressAsync(address_from_mac(peer))
                    .at("look up Bluetooth peer")?,
                "look up Bluetooth peer",
            )
            .await
            {
                Ok(device) => device,
                Err(WindowsBluetoothError::WinRt { source, .. }) if absent(&source) => {
                    return Err(WindowsBluetoothError::PeerUnavailable);
                }
                Err(err) => return Err(err),
            };
            if !device.DeviceInformation().at("query peer information")?.Pairing().at("query peer pairing")?.IsPaired().at("read peer pairing state")? {
                return Err(WindowsBluetoothError::PeerUnavailable);
            }
            let id = RfcommServiceId::FromUuid(remote_uuid).at("select remote RFCOMM UUID")?;
            let result = await_operation(
                device
                    .GetRfcommServicesForIdWithCacheModeAsync(&id, BluetoothCacheMode::Uncached)
                    .at("start remote RFCOMM SDP discovery")?,
                "discover remote RFCOMM service",
            )
            .await?;
            let status = result.Error().at("read discovery status")?;
            if status != BluetoothError::Success {
                return Err(WindowsBluetoothError::Discovery(status));
            }
            // The WinRT collection interface is not Send. Extract the agile
            // endpoint values before awaiting the socket connection.
            let (host, name) = {
                let services = result.Services().at("list matching RFCOMM services")?;
                if services.Size().at("count matching RFCOMM services")? == 0 {
                    return Err(WindowsBluetoothError::ServiceMissing);
                }
                let service = services.GetAt(0).at("open matching RFCOMM service")?;
                (
                    service.ConnectionHostName().at("read remote RFCOMM host")?,
                    service.ConnectionServiceName().at("read remote RFCOMM service name")?,
                )
            };
            let socket = Self(StreamSocket::new().at("create RFCOMM client socket")?);
            let connect = socket
                .0
                .ConnectWithProtectionLevelAsync(&host, &name, PROTECTION)
                .at("start protected RFCOMM connect")?;
            await_action(connect, "connect protected RFCOMM stream").await?;
            Ok(socket)
        })
        .await
        .map_err(|_| WindowsBluetoothError::TimedOut("RFCOMM invitation"))?
    }
}

/// Registration ownership and radio-loss signal are scoped to one listener.
pub struct WindowsRfcommService {
    listener: StreamSocketListener,
    provider: RfcommServiceProvider,
    radio: Radio,
    connection_token: Option<EventRegistrationToken>,
    radio_token: Option<EventRegistrationToken>,
    live: watch::Sender<bool>,
    advertising: bool,
}

impl WindowsRfcommService {
    pub async fn start(
        adapter: &str,
        uuid: GUID,
    ) -> Result<(Self, mpsc::Receiver<WindowsRfcommStream>), WindowsBluetoothError> {
        timeout(DEADLINE, Self::bind(adapter, uuid))
            .await
            .map_err(|_| WindowsBluetoothError::TimedOut("RFCOMM registration"))?
    }

    async fn bind(adapter: &str, uuid: GUID) -> Result<(Self, mpsc::Receiver<WindowsRfcommStream>), WindowsBluetoothError> {
        let (_, radio) = default_radio(adapter).await?;
        let id = RfcommServiceId::FromUuid(uuid).at("select local RFCOMM UUID")?;
        let provider = await_operation(
            RfcommServiceProvider::CreateAsync(&id).at("create RFCOMM provider")?,
            "open RFCOMM provider",
        )
        .await?;
        let listener = StreamSocketListener::new().at("create RFCOMM listener")?;
        let mut service = Self {
            listener,
            provider,
            radio,
            connection_token: None,
            radio_token: None,
            live: watch::channel(true).0,
            advertising: false,
        };

        let live = service.live.clone();
        service.radio_token = Some(service.radio.StateChanged(&TypedEventHandler::<Radio, IInspectable>::new(
            move |radio, _| {
                if radio.as_ref().and_then(|radio| radio.State().ok()) != Some(RadioState::On) {
                    live.send_replace(false);
                }
                Ok(())
            },
        )).at("monitor Bluetooth radio state")?);
        if service.radio.State().at("recheck Bluetooth radio state")? != RadioState::On {
            return Err(WindowsBluetoothError::RadioUnavailable);
        }
        let (send, receive) = mpsc::channel(8);
        let live = service.live.subscribe();
        service.connection_token = Some(
            service
                .listener
                .ConnectionReceived(&TypedEventHandler::<
                    StreamSocketListener,
                    StreamSocketListenerConnectionReceivedEventArgs,
                >::new(move |_, args| {
                    if let Some(args) = args {
                        let stream = WindowsRfcommStream(args.Socket()?);
                        if *live.borrow() {
                            // Full queue and closed registration both close the new socket.
                            let _ = send.try_send(stream);
                        }
                    }
                    Ok(())
                }))
                .at("register RFCOMM accept callback")?,
        );
        let bind = service
            .listener
            .BindServiceNameWithProtectionLevelAsync(
                &id.AsString().at("read RFCOMM service name")?,
                PROTECTION,
            )
            .at("bind protected RFCOMM listener")?;
        await_action(bind, "listen on allocated RFCOMM channel").await?;
        let attributes = service.provider.SdpRawAttributes().at("open RFCOMM SDP attributes")?;
        for &(key, bytes) in SDP_ATTRIBUTES {
            let writer = DataWriter::new().at("create SDP buffer writer")?;
            writer.WriteBytes(bytes).at("write SDP data element")?;
            attributes.Insert(key, &writer.DetachBuffer().at("detach SDP buffer")?).at("set SDP attribute")?;
        }
        service.advertising = true;
        service.provider.StartAdvertisingWithRadioDiscoverability(&service.listener, false)
            .at("publish RFCOMM SDP service")?;
        if !*service.live.borrow() {
            return Err(WindowsBluetoothError::RadioUnavailable);
        }
        Ok((service, receive))
    }

    pub fn registration(&self) -> watch::Receiver<bool> {
        self.live.subscribe()
    }
}

impl Drop for WindowsRfcommService {
    fn drop(&mut self) {
        self.live.send_replace(false);
        if self.advertising {
            if let Err(error) = self.provider.StopAdvertising() {
                log::warn!("Could not stop Windows RFCOMM advertising: {error}");
            }
        }
        if let Some(token) = self.connection_token.take() {
            let _ = self.listener.RemoveConnectionReceived(token);
        }
        let _ = self.listener.Close();
        if let Some(token) = self.radio_token.take() {
            let _ = self.radio.RemoveStateChanged(token);
        }
    }
}

fn pairing_kind(kind: windows::Devices::Enumeration::DevicePairingKinds) -> crate::windows_pairing::PairingKind {
    use windows::Devices::Enumeration::DevicePairingKinds as K;
    if kind == K::ConfirmOnly {
        crate::windows_pairing::PairingKind::ConfirmOnly
    } else if kind == K::DisplayPin {
        crate::windows_pairing::PairingKind::DisplayPin
    } else if kind == K::ProvidePin {
        crate::windows_pairing::PairingKind::ProvidePin
    } else if kind == K::ConfirmPinMatch {
        crate::windows_pairing::PairingKind::ConfirmPinMatch
    } else if kind == K::ProvidePasswordCredential {
        crate::windows_pairing::PairingKind::ProvidePasswordCredential
    } else {
        crate::windows_pairing::PairingKind::Unknown(kind.0)
    }
}

/// Explicit outbound SSP pairing. Windows controls association UI/consent; this
/// handler only applies app policy. ConfirmOnly/Just Works is accepted only when
/// explicitly requested. Numeric comparison and PIN/password ceremonies are
/// cancelled and never silently accepted. No PINs or secrets are logged.
pub async fn pair_device_confirm_only(
    peer: MacAddr6,
    policy: crate::windows_pairing::PairingPolicy,
) -> Result<(), WindowsBluetoothError> {
    timeout(DEADLINE, async {
        let device = await_operation(
            BluetoothDevice::FromBluetoothAddressAsync(address_from_mac(peer))
                .at("look up Bluetooth peer for pairing")?,
            "open Bluetooth peer for pairing",
        )
        .await?;
        let info = device.DeviceInformation().at("read peer device information")?;
        let pairing = info.Pairing().at("read pairing state")?;
        if pairing.IsPaired().at("read paired state")? {
            log::info!("Windows Bluetooth pairing: peer {peer} already paired");
            return Ok(());
        }
        let custom = pairing.Custom().at("open custom pairing")?;
        let handler = TypedEventHandler::<windows::Devices::Enumeration::DeviceInformationCustomPairing, DevicePairingRequestedEventArgs>::new(
            move |_sender, args| {
                let Some(args) = args else { return Ok(()); };
                let kind = pairing_kind(args.PairingKind()?);
                let decision = policy.decide(kind);
                match decision {
                    crate::windows_pairing::PairingDecision::Accept => {
                        // ConfirmOnly/Just Works: no PIN/passkey is accepted or logged.
                        args.Accept()?;
                    }
                    crate::windows_pairing::PairingDecision::Cancel => {
                        // Cancel by not accepting; WinRT completes the request when
                        // the handler returns without acceptance.
                    }
                }
                let _ = decision;
                Ok(())
            },
        );
        let token = custom.PairingRequested(&handler).at("register pairing ceremony handler")?;
        // Reconciled with socket PROTECTION (BluetoothEncryptionWithAuthentication):
        // request the same minimum pairing protection level for the explicit
        // ConfirmOnly/Just Works ceremony. Numeric-comparison ConfirmPinMatch is
        // still cancelled by policy in the PairingRequested handler above.
        let pair = custom
            .PairWithProtectionLevelAsync(
                DevicePairingKinds::ConfirmOnly,
                DevicePairingProtectionLevel::EncryptionAndAuthentication,
            )
            .at("start ConfirmOnly pairing")?;
        let result = await_operation(pair, "complete pairing ceremony").await?;
        let _ = custom.RemovePairingRequested(token);
        let status = result.Status().at("read pairing result status")?;
        log::info!("Windows Bluetooth pairing: peer {peer} ceremony completed with status {status:?}");
        match status {
            DevicePairingResultStatus::Paired
            | DevicePairingResultStatus::AlreadyPaired => Ok(()),
            DevicePairingResultStatus::OperationAlreadyInProgress => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Windows pairing already in progress",
            )
            .into()),
            DevicePairingResultStatus::PairingCanceled
            | DevicePairingResultStatus::AuthenticationTimeout
            | DevicePairingResultStatus::AuthenticationFailure
            | DevicePairingResultStatus::AuthenticationNotAllowed
            | DevicePairingResultStatus::RejectedByHandler
            | DevicePairingResultStatus::Failed => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("Windows pairing did not complete: {status:?}"),
            )
            .into()),
            _ => Err(io::Error::new(
                io::ErrorKind::Other,
                format!("Windows pairing returned unexpected status: {status:?}"),
            )
            .into()),
        }
    })
    .await
    .map_err(|_| WindowsBluetoothError::TimedOut("pairing ceremony"))?
}
