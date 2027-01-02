//! Experimental Linux system-usbmux provider. It never changes USB
//! configurations, installs drivers, pairs a device or starts a daemon.
//! Only a specifically selected USB device with an existing pairing record
//! is eligible. No secrets are included in error messages.
use crate::host_ncm_linux::canonical_udid;
use crate::{CarkitStream, HostNcmInterface, HostUsbAttachment, resolve_paired_host_ncm};
use plist::{Dictionary, Value};
use rustls::{
    ClientConfig, DigitallySignedStruct, SignatureScheme,
    client::{
        Resumption,
        danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    },
    crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature},
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, pem::PemObject},
};
use std::{
    io::{self, Cursor},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::UnixStream,
    time::timeout,
};
use tokio_rustls::{TlsConnector, client::TlsStream};

const MAX_MESSAGE: usize = 1024 * 1024;
const MUX_HEADER: usize = 16;
const LOCKDOWN_PORT: u16 = 62078;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

type Result<T> = io::Result<T>;
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
pub type HostCarkitStream = CarkitStream<TlsStream<UnixStream>, LockdownLease>;

/// Owns the originating authenticated lockdown session and its opaque ID.
/// Neither is logged or exposed through the public API.
pub struct LockdownLease {
    stream: TlsStream<UnixStream>,
    session_id: String,
}

impl HostCarkitStream {
    /// Close the service before requesting StopSession on lockdown.
    /// The deadline covers the entire exchange; dropping the future
    /// also drops both owned connections on cancellation.
    pub async fn close(self) -> Result<()> {
        let (service, lockdown) = self.into_parts();
        close_transport(service, lockdown.stream, lockdown.session_id, CLOSE_TIMEOUT).await
    }
}

async fn close_transport<S, L>(mut service: S, mut lockdown: L, session_id: String, deadline: Duration) -> Result<()>
where
    S: AsyncWrite + Unpin,
    L: AsyncRead + AsyncWrite + Unpin,
{
    timeout(deadline, async move {
        // Drop the carkit connection even when the TLS shutdown fails.
        // Attempt StopSession only after it has been released.
        let service_result = service.shutdown().await;
        drop(service);
        let mut request = lockdown_request("StopSession");
        request.insert("SessionID".into(), Value::String(session_id));
        let reply = lockdown_exchange(&mut lockdown, &request).await?;
        require_request(&reply, "StopSession")?;
        // Lockdown may close or disable TLS after the response. The
        // authenticated StopSession response is the important boundary;
        // still attempt the TLS close and always drop the socket.
        lockdown.shutdown().await?;
        service_result
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "wired transport close timed out"))?
}

fn bad(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn denied(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message)
}

fn encode(value: &Dictionary) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    Value::Dictionary(value.clone())
        .to_writer_xml(&mut data)
        .map_err(|_| bad("cannot encode control message"))?;
    if data.len() > MAX_MESSAGE {
        return Err(bad("control message too large"));
    }
    Ok(data)
}
fn decode(data: Vec<u8>) -> Result<Dictionary> {
    Value::from_reader(Cursor::new(data))
        .map_err(|_| bad("invalid control plist"))?
        .into_dictionary()
        .ok_or_else(|| bad("control plist is not a dictionary"))
}
fn string(d: &Dictionary, key: &str) -> Result<String> {
    d.get(key)
        .and_then(Value::as_string)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| bad("missing control string"))
}
fn number(d: &Dictionary, key: &str) -> Result<u64> {
    d.get(key)
        .and_then(Value::as_unsigned_integer)
        .ok_or_else(|| bad("missing control integer"))
}
fn bytes<'a>(d: &'a Dictionary, key: &str) -> Result<&'a [u8]> {
    d.get(key)
        .and_then(Value::as_data)
        .filter(|b| !b.is_empty())
        .ok_or_else(|| bad("missing pairing data"))
}
fn request(kind: &str) -> Dictionary {
    let mut d = Dictionary::new();
    d.insert("MessageType".into(), Value::String(kind.into()));
    d.insert("ClientVersionString".into(), Value::String("CatPlay".into()));
    d.insert("ProgName".into(), Value::String("CatPlay".into()));
    d.insert("kLibUSBMuxVersion".into(), Value::Integer(3u64.into()));
    d
}
async fn mux_exchange<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, d: &Dictionary, tag: u32) -> Result<Dictionary> {
    let data = encode(d)?;
    let mut header = [0u8; MUX_HEADER];
    for (i, n) in [(0, (data.len() + MUX_HEADER) as u32), (4, 1), (8, 8), (12, tag)] {
        header[i..i + 4].copy_from_slice(&n.to_le_bytes());
    }
    s.write_all(&header).await?;
    s.write_all(&data).await?;
    s.flush().await?;
    s.read_exact(&mut header).await?;
    let field = |i: usize| u32::from_le_bytes(header[i..i + 4].try_into().unwrap());
    let len = field(0) as usize;
    if !(MUX_HEADER..=MAX_MESSAGE + MUX_HEADER).contains(&len) || field(4) != 1 || field(8) != 8 || field(12) != tag {
        return Err(bad("invalid usbmux response header"));
    }
    let mut data = vec![0; len - MUX_HEADER];
    s.read_exact(&mut data).await?;
    decode(data)
}
async fn lockdown_exchange<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, d: &Dictionary) -> Result<Dictionary> {
    let data = encode(d)?;
    s.write_all(&(data.len() as u32).to_be_bytes()).await?;
    s.write_all(&data).await?;
    s.flush().await?;
    let len = s.read_u32().await? as usize;
    if len == 0 || len > MAX_MESSAGE {
        return Err(bad("invalid lockdown message length"));
    }
    let mut data = vec![0; len];
    s.read_exact(&mut data).await?;
    let reply = decode(data)?;
    if reply.contains_key("Error") {
        return Err(denied("lockdown rejected request"));
    }
    Ok(reply)
}
fn lockdown_request(kind: &str) -> Dictionary {
    let mut d = Dictionary::new();
    d.insert("Request".into(), Value::String(kind.into()));
    d.insert("Label".into(), Value::String("CatPlay".into()));
    d
}
fn require_request(reply: &Dictionary, kind: &str) -> Result<()> {
    if reply.get("Request").and_then(Value::as_string) != Some(kind) {
        return Err(bad("unexpected lockdown response"));
    }
    Ok(())
}
#[derive(Debug, PartialEq, Eq)]
struct SelectedDevice {
    id: u32,
    // Use the exact daemon-advertised spelling for ReadPairRecord.
    serial: String,
}

fn selected_device(reply: &Dictionary, udid: &str) -> Result<SelectedDevice> {
    let canonical = canonical_udid(udid).ok_or_else(|| bad("invalid selected USB device identifier"))?;
    let devices = reply
        .get("DeviceList")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("missing usbmux device list"))?;
    let mut found = None;
    for dev in devices {
        let d = dev
            .as_dictionary()
            .ok_or_else(|| bad("invalid usbmux device"))?;
        let p = d
            .get("Properties")
            .and_then(Value::as_dictionary)
            .ok_or_else(|| bad("invalid usbmux properties"))?;
        if p.get("ConnectionType").and_then(Value::as_string) != Some("USB") {
            continue;
        }
        let Some(serial) = p.get("SerialNumber").and_then(Value::as_string) else {
            continue;
        };
        if canonical_udid(serial).as_deref() != Some(canonical.as_str()) {
            continue;
        }
        let id = u32::try_from(number(d, "DeviceID")?).map_err(|_| bad("invalid usbmux device ID"))?;
        if id == 0
            || found
                .replace(SelectedDevice {
                    id,
                    serial: serial.to_owned(),
                })
                .is_some()
        {
            return Err(bad("ambiguous selected USB device"));
        }
    }
    found.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "selected USB device not present"))
}

struct Pairing {
    host_id: String,
    system_buid: String,
    device_cert: CertificateDer<'static>,
    host_cert: CertificateDer<'static>,
    host_key: PrivateKeyDer<'static>,
}
impl Pairing {
    fn parse(d: &Dictionary, udid: &str) -> Result<Self> {
        let canonical = canonical_udid(udid).ok_or_else(|| bad("invalid pairing identifier"))?;
        if let Some(v) = d.get("UDID") {
            if v.as_string().and_then(canonical_udid).as_deref() != Some(canonical.as_str()) {
                return Err(denied("pairing record device mismatch"));
            }
        }
        Ok(Self {
            host_id: string(d, "HostID")?,
            system_buid: string(d, "SystemBUID")?,
            device_cert: CertificateDer::from_pem_slice(bytes(d, "DeviceCertificate")?)
                .map_err(|_| bad("invalid paired device certificate"))?,
            host_cert: CertificateDer::from_pem_slice(bytes(d, "HostCertificate")?).map_err(|_| bad("invalid paired host certificate"))?,
            host_key: PrivateKeyDer::from_pem_slice(bytes(d, "HostPrivateKey")?).map_err(|_| bad("invalid paired host key"))?,
        })
    }
    fn tls_config(&self) -> Result<Arc<ClientConfig>> {
        let provider = rustls::crypto::ring::default_provider();
        let verifier = Arc::new(PairedDeviceVerifier {
            certificate: self.device_cert.clone(),
            algorithms: provider.signature_verification_algorithms,
        });
        let mut config = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .map_err(|_| bad("invalid TLS versions"))?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_client_auth_cert(vec![self.host_cert.clone()], self.host_key.clone_key())
            .map_err(|_| bad("invalid TLS client identity"))?;
        config.enable_sni = false;
        // Every connection must prove possession of the paired device key.
        config.resumption = Resumption::disabled();
        Ok(Arc::new(config))
    }
}

/// Trust the exact certificate from the pre-existing local pairing record,
/// not DNS PKI. Never waive handshake-signature verification.
#[derive(Debug)]
struct PairedDeviceVerifier {
    certificate: CertificateDer<'static>,
    algorithms: WebPkiSupportedAlgorithms,
}
impl ServerCertVerifier for PairedDeviceVerifier {
    fn verify_server_cert(
        &self,
        end: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        if end.as_ref() != self.certificate.as_ref() {
            return Err(rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer));
        }
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.algorithms)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}
async fn upgrade(s: UnixStream, config: Arc<ClientConfig>) -> Result<TlsStream<UnixStream>> {
    TlsConnector::from(config)
        .connect(ServerName::try_from("Device").expect("constant server name"), s)
        .await
}

/// A matched TLS control stream and NCM attachment. This is not yet an
/// authenticated AirPlay peer or an active iAP2 session.
pub struct BoundHostCarkit {
    stream: HostCarkitStream,
    attachment: HostUsbAttachment,
    udid: String,
    ncm: HostNcmInterface,
}

impl BoundHostCarkit {
    pub fn ncm(&self) -> &HostNcmInterface {
        &self.ncm
    }

    /// Revalidate after iAP2 negotiation, after binding a listener and before
    /// admission. A snapshot is not an atomic kernel attachment handle.
    pub fn revalidate(&self) -> Result<()> {
        if resolve_paired_host_ncm(&self.attachment, &self.udid)? != self.ncm {
            return Err(denied("paired NCM interface changed"));
        }
        Ok(())
    }

    /// Construct the existing iAP2 client with a real MFi signer and an
    /// explicit descriptor-derived identification interface. The latter
    /// is deliberately distinct from the AV NCM control interface.
    pub fn into_iap2(
        self,
        mfi: catplay_mfi::MfiDeficeRef,
        identity: crate::CarPlaySessionIdentity,
        advertised_interface: u8,
    ) -> Result<BoundHostIap2> {
        self.revalidate()?;
        let (session, handshake) = crate::iap2_session::HostWiredSession::new(mfi.clone(), identity, advertised_interface);
        let (client, drain) =
            catplay_iap2_client::tokio::AsyncClient::new(false, catplay_iap2_client::CsmRemote::usb_gadget(), Box::new(session));
        let pipe = catplay_iap2_client::tokio::AsyncClientStream::new(client, drain, self.stream);
        Ok(BoundHostIap2 {
            pipe,
            attachment: self.attachment,
            udid: self.udid,
            ncm: self.ncm,
            handshake,
            mfi,
        })
    }
}

/// The USB attachment identity remains owned for the entire iAP2 session.
pub struct BoundHostIap2 {
    pub(crate) pipe: catplay_iap2_client::tokio::AsyncClientStream<HostCarkitStream>,
    attachment: HostUsbAttachment,
    udid: String,
    ncm: HostNcmInterface,
    handshake: crate::iap2_session::HostWiredHandshake,
    pub(crate) mfi: catplay_mfi::MfiDeficeRef,
}

impl BoundHostIap2 {
    pub fn ncm(&self) -> &HostNcmInterface {
        &self.ncm
    }

    pub fn revalidate(&self) -> Result<()> {
        if resolve_paired_host_ncm(&self.attachment, &self.udid)? != self.ncm {
            return Err(denied("paired NCM interface changed"));
        }
        Ok(())
    }

    /// This means the phone reports wired availability after identification
    /// and MFi success. It does not mean the listener is bound or authenticated.
    pub fn handshake(&self) -> Result<crate::iap2_session::HostWiredStatus> {
        self.revalidate()?;
        Ok(self.handshake.status())
    }

    pub fn pipe_mut(&mut self) -> Result<&mut catplay_iap2_client::tokio::AsyncClientStream<HostCarkitStream>> {
        self.revalidate()?;
        Ok(&mut self.pipe)
    }

    pub async fn shutdown(self) {
        let stream = self.pipe.into_shutdown_stream().await;
        if let Err(err) = stream.close().await {
            // Report a category, never peer-provided strings/session IDs.
            log::debug!("Wired control close incomplete: {:?}", err.kind());
        }
    }
}

/// Local daemon transport; caller explicitly selects a previously trusted
/// USB device by UDID. No network daemon endpoints or automatic pairing.
pub struct SystemMux {
    socket: PathBuf,
}
impl SystemMux {
    pub fn new(socket: impl AsRef<Path>) -> Self {
        Self {
            socket: socket.as_ref().into(),
        }
    }
    async fn exchange(&self, d: &Dictionary) -> Result<Dictionary> {
        mux_exchange(&mut UnixStream::connect(&self.socket).await?, d, 1).await
    }
    async fn selected_device(&self, udid: &str) -> Result<SelectedDevice> {
        selected_device(&self.exchange(&request("ListDevices")).await?, udid)
    }
    async fn connect_port(&self, udid: &str, device: &SelectedDevice, port: u16) -> Result<UnixStream> {
        if port == 0 || self.selected_device(udid).await? != *device {
            return Err(denied("USB device changed"));
        }
        let mut s = UnixStream::connect(&self.socket).await?;
        let mut d = request("Connect");
        d.insert("DeviceID".into(), Value::Integer(u64::from(device.id).into()));
        d.insert("PortNumber".into(), Value::Integer(u64::from(port.to_be()).into()));
        let reply = mux_exchange(&mut s, &d, 1).await?;
        if reply.get("MessageType").and_then(Value::as_string) != Some("Result") || number(&reply, "Number")? != 0 {
            return Err(denied("usbmux connect rejected"));
        }
        Ok(s)
    }
    /// Opens a control session only for a matching selected Apple attachment.
    /// USB configuration must already be 6; no network or USB state changes.
    pub async fn open_bound_carkit(&self, udid: &str, attachment: HostUsbAttachment) -> Result<BoundHostCarkit> {
        let ncm = resolve_paired_host_ncm(&attachment, udid)?;
        let stream = self.open_carkit(udid).await?;
        let bound = BoundHostCarkit {
            stream,
            attachment,
            udid: udid.to_owned(),
            ncm,
        };
        bound.revalidate()?;
        Ok(bound)
    }

    /// This experimental entry point opens only the control plane. Caller
    /// must separately verify configuration 6, NCM/AV association and MFi.
    pub async fn open_carkit(&self, udid: &str) -> Result<HostCarkitStream> {
        if canonical_udid(udid).is_none() {
            return Err(bad("invalid selected device identifier"));
        }
        timeout(REQUEST_TIMEOUT, self.open(udid))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "carkit setup timed out"))?
    }
    async fn open(&self, udid: &str) -> Result<HostCarkitStream> {
        let device = self.selected_device(udid).await?;
        let mut read_pair = request("ReadPairRecord");
        read_pair.insert("PairRecordID".into(), Value::String(device.serial.clone()));
        let reply = self.exchange(&read_pair).await?;
        let pairing = Pairing::parse(&decode(bytes(&reply, "PairRecordData")?.to_vec())?, udid)?;
        let config = pairing.tls_config()?;
        let mut raw = self.connect_port(udid, &device, LOCKDOWN_PORT).await?;
        let mut start = lockdown_request("StartSession");
        start.insert("HostID".into(), Value::String(pairing.host_id));
        start.insert("SystemBUID".into(), Value::String(pairing.system_buid));
        let reply = lockdown_exchange(&mut raw, &start).await?;
        require_request(&reply, "StartSession")?;
        let session_id = string(&reply, "SessionID")?;
        if reply.get("EnableSessionSSL").and_then(Value::as_boolean) != Some(true) {
            return Err(denied("lockdown TLS required"));
        }
        let mut lockdown = upgrade(raw, config.clone()).await?;
        let mut service = lockdown_request("StartService");
        service.insert("Service".into(), Value::String("com.apple.carkit.service".into()));
        let reply = lockdown_exchange(&mut lockdown, &service).await?;
        require_request(&reply, "StartService")?;
        if reply.get("EnableServiceSSL").and_then(Value::as_boolean) != Some(true) {
            return Err(denied("carkit TLS required"));
        }
        let port = u16::try_from(number(&reply, "Port")?).map_err(|_| bad("invalid carkit port"))?;
        let service = upgrade(self.connect_port(udid, &device, port).await?, config).await?;
        if self.selected_device(udid).await? != device {
            return Err(denied("USB device changed"));
        }
        Ok(CarkitStream::new(
            service,
            LockdownLease {
                stream: lockdown,
                session_id,
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openssl::{
        asn1::Asn1Time,
        hash::MessageDigest,
        pkey::PKey,
        rsa::Rsa,
        x509::{X509, X509NameBuilder},
    };
    use rustls::ServerConfig;
    use tokio::io::duplex;
    use tokio_rustls::TlsAcceptor;

    fn selected_id(reply: &Dictionary, udid: &str) -> Result<u32> {
        Ok(selected_device(reply, udid)?.id)
    }

    #[test]
    fn canonical_aliases_match_but_duplicate_aliases_are_rejected() {
        let dashed = "00008140-0011223344556677";
        let raw = "000081400011223344556677";
        let reply = devices(vec![device(dashed, "USB", 8)]);
        let chosen = selected_device(&reply, raw).unwrap();
        assert_eq!(chosen.serial, dashed);
        assert_eq!(chosen.id, 8);
        assert!(selected_device(&devices(vec![device(dashed, "USB", 8), device(raw, "USB", 9)]), raw).is_err());
        assert!(selected_device(&reply, "abc").is_err());
    }
    fn dict<const N: usize>(fields: [(&str, Value); N]) -> Dictionary {
        fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
    }
    fn text(s: &str) -> Value {
        Value::String(s.into())
    }
    fn uint(n: u64) -> Value {
        Value::Integer(n.into())
    }
    fn device(udid: &str, connection: &str, id: u64) -> Value {
        Value::Dictionary(dict([
            ("DeviceID", uint(id)),
            (
                "Properties",
                Value::Dictionary(dict([("SerialNumber", text(udid)), ("ConnectionType", text(connection))])),
            ),
        ]))
    }
    fn devices(list: Vec<Value>) -> Dictionary {
        dict([("DeviceList", Value::Array(list))])
    }

    #[test]
    fn selects_only_one_exact_usb_device() {
        let usb = device("00008140-0011223344556677", "USB", 8);
        assert_eq!(
            selected_id(
                &devices(vec![
                    device("00008140-0011223344556677", "Network", 7),
                    device("00008140-0011223344556678", "USB", 9),
                    usb.clone()
                ]),
                "00008140-0011223344556677"
            )
            .unwrap(),
            8
        );
        assert!(selected_id(&devices(vec![usb.clone(), usb]), "00008140-0011223344556677").is_err());
        assert!(
            selected_id(
                &devices(vec![device("00008140-0011223344556677", "Network", 8)]),
                "00008140-0011223344556677"
            )
            .is_err()
        );
        assert!(
            selected_id(
                &devices(vec![device("00008140-0011223344556677", "USB", 0)]),
                "00008140-0011223344556677"
            )
            .is_err()
        );
    }

    async fn read_mux(s: &mut (impl AsyncReadExt + Unpin)) -> (u32, Dictionary) {
        let mut h = [0; MUX_HEADER];
        s.read_exact(&mut h).await.unwrap();
        let len = u32::from_le_bytes(h[..4].try_into().unwrap()) as usize;
        assert!((MUX_HEADER..=MAX_MESSAGE + MUX_HEADER).contains(&len));
        let mut payload = vec![0; len - MUX_HEADER];
        s.read_exact(&mut payload).await.unwrap();
        (u32::from_le_bytes(h[12..16].try_into().unwrap()), decode(payload).unwrap())
    }
    async fn write_mux(s: &mut (impl AsyncWriteExt + Unpin), tag: u32, d: &Dictionary) {
        let bytes = encode(d).unwrap();
        for x in [(bytes.len() + MUX_HEADER) as u32, 1, 8, tag] {
            s.write_all(&x.to_le_bytes()).await.unwrap();
        }
        // A tiny duplex capacity and segmented writes exercise partial I/O.
        for chunk in bytes.chunks(19) {
            s.write_all(chunk).await.unwrap();
        }
        s.flush().await.unwrap();
    }
    #[tokio::test]
    async fn mux_rejects_mismatched_tag_and_oversized_length() {
        for bad_len in [false, true] {
            let (mut a, mut b) = duplex(64);
            let server = async {
                let (tag, _) = read_mux(&mut b).await;
                let len = if bad_len {
                    (MAX_MESSAGE + MUX_HEADER + 1) as u32
                } else {
                    MUX_HEADER as u32
                };
                for n in [len, 1, 8, if bad_len { tag } else { tag + 1 }] {
                    b.write_all(&n.to_le_bytes()).await.unwrap();
                }
            };
            let req = request("ListDevices");
            let (result, _) = tokio::join!(mux_exchange(&mut a, &req, 3), server);
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        }
    }
    async fn read_lock(s: &mut (impl AsyncReadExt + Unpin)) -> Dictionary {
        let len = s.read_u32().await.unwrap() as usize;
        assert!(len <= MAX_MESSAGE);
        let mut data = vec![0; len];
        s.read_exact(&mut data).await.unwrap();
        decode(data).unwrap()
    }
    async fn write_lock(s: &mut (impl AsyncWriteExt + Unpin), d: &Dictionary) {
        let bytes = encode(d).unwrap();
        s.write_u32(bytes.len() as u32).await.unwrap();
        s.write_all(&bytes).await.unwrap();
        s.flush().await.unwrap();
    }

    #[tokio::test]
    async fn lockdown_rejects_protocol_error_and_invalid_length() {
        for protocol_error in [false, true] {
            let (mut a, mut b) = duplex(64);
            let server = async {
                let _ = read_lock(&mut b).await;
                if protocol_error {
                    write_lock(&mut b, &dict([("Error", text("InvalidHostID"))])).await;
                } else {
                    b.write_u32((MAX_MESSAGE + 1) as u32).await.unwrap();
                }
            };
            let req = lockdown_request("StartSession");
            let (result, _) = tokio::join!(lockdown_exchange(&mut a, &req), server);
            assert_eq!(
                result.unwrap_err().kind(),
                if protocol_error {
                    io::ErrorKind::PermissionDenied
                } else {
                    io::ErrorKind::InvalidData
                }
            );
        }
    }

    struct TestCert {
        cert: X509,
        key: PKey<openssl::pkey::Private>,
    }
    impl TestCert {
        fn new(name: &str) -> Self {
            let key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
            let mut name_builder = X509NameBuilder::new().unwrap();
            name_builder.append_entry_by_text("CN", name).unwrap();
            let name = name_builder.build();
            let mut builder = X509::builder().unwrap();
            builder.set_version(2).unwrap();
            builder.set_subject_name(&name).unwrap();
            builder.set_issuer_name(&name).unwrap();
            builder.set_pubkey(&key).unwrap();
            builder
                .set_not_before(&Asn1Time::days_from_now(0).unwrap())
                .unwrap();
            builder
                .set_not_after(&Asn1Time::days_from_now(1).unwrap())
                .unwrap();
            builder.sign(&key, MessageDigest::sha256()).unwrap();
            Self {
                cert: builder.build(),
                key,
            }
        }
        fn der(&self) -> CertificateDer<'static> {
            CertificateDer::from(self.cert.to_der().unwrap())
        }
        fn private(&self) -> PrivateKeyDer<'static> {
            PrivateKeyDer::from_pem_slice(&self.key.private_key_to_pem_pkcs8().unwrap()).unwrap()
        }
    }
    fn record(device: &TestCert, host: &TestCert) -> Dictionary {
        dict([
            ("UDID", text("00008140-0011223344556677")),
            ("HostID", text("host")),
            ("SystemBUID", text("system")),
            ("DeviceCertificate", Value::Data(device.cert.to_pem().unwrap())),
            ("HostCertificate", Value::Data(host.cert.to_pem().unwrap())),
            ("HostPrivateKey", Value::Data(host.key.private_key_to_pem_pkcs8().unwrap())),
        ])
    }
    fn acceptor(cert: &TestCert) -> TlsAcceptor {
        let server = ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.der()], cert.private())
            .unwrap();
        TlsAcceptor::from(Arc::new(server))
    }
    #[tokio::test]
    async fn tls_accepts_paired_device_and_rejects_different_certificate() {
        let device = TestCert::new("device");
        let host = TestCert::new("host");
        let other = TestCert::new("other");
        let pair = record(&device, &host);
        assert!(Pairing::parse(&pair, "00008140-0011223344556678").is_err());
        let config = Pairing::parse(&pair, "00008140-0011223344556677")
            .unwrap()
            .tls_config()
            .unwrap();
        for (server, expected) in [(&device, true), (&other, false)] {
            let (a, b) = UnixStream::pair().unwrap();
            let accept = acceptor(server);
            let (client, server) = tokio::join!(upgrade(a, config.clone()), accept.accept(b));
            assert_eq!(client.is_ok(), expected);
            assert_eq!(server.is_ok(), expected);
        }
    }

    #[tokio::test]
    async fn tls_rejects_pinned_certificate_with_wrong_signing_key() {
        use rustls::{
            server::ResolvesServerCert,
            sign::{CertifiedKey, SingleCertAndKey},
        };
        let device = TestCert::new("device");
        let host = TestCert::new("host");
        let other = TestCert::new("other");
        let provider = rustls::crypto::ring::default_provider();
        let wrong_key = provider
            .key_provider
            .load_private_key(other.private())
            .unwrap();
        let wrong = CertifiedKey::new(vec![device.der()], wrong_key);
        // Bypass the server-side key-match constructor to simulate a peer
        // that presents the expected certificate but cannot prove possession.
        let resolver: Arc<dyn ResolvesServerCert> = Arc::new(SingleCertAndKey::from(wrong));
        let server = ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(resolver);
        let accept = TlsAcceptor::from(Arc::new(server));
        let config = Pairing::parse(&record(&device, &host), "00008140-0011223344556677")
            .unwrap()
            .tls_config()
            .unwrap();
        let (a, b) = UnixStream::pair().unwrap();
        let (client, _) = tokio::join!(upgrade(a, config), accept.accept(b));
        assert!(client.is_err());
    }

    struct SocketDir(PathBuf);
    impl Drop for SocketDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    #[tokio::test]
    async fn mock_daemon_opens_carkit_with_retained_lockdown() {
        use std::sync::Mutex;
        use tokio::net::UnixListener;
        static NEXT: Mutex<u64> = Mutex::new(0);
        let next = {
            let mut next = NEXT.lock().unwrap();
            let value = *next;
            *next = value.wrapping_add(1);
            value
        };
        let dir = SocketDir(std::env::temp_dir().join(format!(
            "catplay-mux-{}-{}",
            std::process::id(),
            next
        )));
        std::fs::create_dir(&dir.0).unwrap();
        let path = dir.0.join("mux.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let device = TestCert::new("device");
        let host = TestCert::new("host");
        let mut pair_bytes = Vec::new();
        Value::Dictionary(record(&device, &host))
            .to_writer_binary(&mut pair_bytes)
            .unwrap();
        let accept = acceptor(&device);
        let fake = async move {
            let mut workers = Vec::new();
            let mut connects = Vec::new();
            for _ in 0..7 {
                let (mut s, _) = listener.accept().await.unwrap();
                let (tag, d) = read_mux(&mut s).await;
                match d.get("MessageType").unwrap().as_string().unwrap() {
                    "ListDevices" => write_mux(&mut s, tag, &devices(vec![self::device("00008140-0011223344556677", "USB", 8)])).await,
                    "ReadPairRecord" => {
                        assert_eq!(string(&d, "PairRecordID").unwrap(), "00008140-0011223344556677");
                        write_mux(&mut s, tag, &dict([("PairRecordData", Value::Data(pair_bytes.clone()))])).await;
                    }
                    "Connect" => {
                        assert_eq!(number(&d, "DeviceID").unwrap(), 8);
                        let port = u16::from_be(number(&d, "PortNumber").unwrap() as u16);
                        connects.push(port);
                        write_mux(&mut s, tag, &dict([("MessageType", text("Result")), ("Number", uint(0))])).await;
                        let accept = accept.clone();
                        workers.push(tokio::spawn(async move {
                            if port == LOCKDOWN_PORT {
                                let start = read_lock(&mut s).await;
                                assert_eq!(string(&start, "Request").unwrap(), "StartSession");
                                assert_eq!(string(&start, "HostID").unwrap(), "host");
                                assert_eq!(string(&start, "SystemBUID").unwrap(), "system");
                                write_lock(
                                    &mut s,
                                    &dict([
                                        ("Request", text("StartSession")),
                                        ("SessionID", text("s")),
                                        ("EnableSessionSSL", Value::Boolean(true)),
                                    ]),
                                )
                                .await;
                                let mut tls = accept.accept(s).await.unwrap();
                                let service = read_lock(&mut tls).await;
                                assert_eq!(string(&service, "Service").unwrap(), "com.apple.carkit.service");
                                write_lock(
                                    &mut tls,
                                    &dict([
                                        ("Request", text("StartService")),
                                        ("Port", uint(1234)),
                                        ("EnableServiceSSL", Value::Boolean(true)),
                                    ]),
                                )
                                .await;
                                let stop = read_lock(&mut tls).await;
                                assert_eq!(string(&stop, "Request").unwrap(), "StopSession");
                                assert_eq!(string(&stop, "SessionID").unwrap(), "s");
                                write_lock(&mut tls, &dict([("Request", text("StopSession"))])).await;
                                let mut b = [0];
                                assert_eq!(tls.read(&mut b).await.unwrap(), 0);
                            } else {
                                assert_eq!(port, 1234);
                                let mut tls = accept.accept(s).await.unwrap();
                                let mut b = [0; 4];
                                tls.read_exact(&mut b).await.unwrap();
                                tls.write_all(&b).await.unwrap();
                                tls.flush().await.unwrap();
                                assert_eq!(tls.read(&mut b).await.unwrap(), 0);
                            }
                        }));
                    }
                    _ => panic!("unexpected fake daemon request"),
                }
            }
            assert_eq!(connects, [LOCKDOWN_PORT, 1234]);
            for task in workers {
                task.await.unwrap();
            }
        };
        let client = async {
            let mut stream = SystemMux::new(path)
                .open_carkit("00008140-0011223344556677")
                .await
                .unwrap();
            stream.write_all(b"test").await.unwrap();
            stream.flush().await.unwrap();
            let mut buf = [0; 4];
            stream.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"test");
            stream.close().await.unwrap();
        };
        timeout(Duration::from_secs(10), async {
            tokio::join!(fake, client);
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn graceful_close_releases_service_before_stop_session() {
        let (service, mut service_peer) = duplex(64);
        let (lockdown, mut lock_peer) = duplex(512);
        let peer = async {
            let request = read_lock(&mut lock_peer).await;
            assert_eq!(string(&request, "Request").unwrap(), "StopSession");
            assert_eq!(string(&request, "SessionID").unwrap(), "opaque");
            // The service must already have closed its write side.
            let mut b = [0];
            assert_eq!(service_peer.read(&mut b).await.unwrap(), 0);
            write_lock(&mut lock_peer, &dict([("Request", text("StopSession"))])).await;
            assert_eq!(lock_peer.read(&mut b).await.unwrap(), 0);
        };
        let (result, _) = tokio::join!(close_transport(service, lockdown, "opaque".into(), Duration::from_secs(2)), peer);
        result.unwrap();
    }

    #[tokio::test]
    async fn graceful_close_times_out_and_drops_both_transports() {
        let (service, mut service_peer) = duplex(64);
        let (lockdown, mut lock_peer) = duplex(512);
        let peer = async {
            let _ = read_lock(&mut lock_peer).await;
            // Never reply. The close future must release the connection.
            let mut b = [0];
            assert_eq!(lock_peer.read(&mut b).await.unwrap(), 0);
            assert_eq!(service_peer.read(&mut b).await.unwrap(), 0);
        };
        let (result, _) = tokio::join!(
            close_transport(service, lockdown, "opaque".into(), Duration::from_millis(100)),
            peer
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn graceful_close_rejects_wrong_stop_response() {
        let (service, _service_peer) = duplex(64);
        let (lockdown, mut peer) = duplex(512);
        let server = async {
            let _ = read_lock(&mut peer).await;
            write_lock(&mut peer, &dict([("Request", text("StartSession"))])).await;
        };
        let (result, _) = tokio::join!(close_transport(service, lockdown, "opaque".into(), Duration::from_secs(2)), server);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
    }
}
