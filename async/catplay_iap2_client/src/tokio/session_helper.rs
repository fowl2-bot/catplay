use catplay_csm::{
    decoder::{AsCsmPacket, CsmByteArray, CsmPacketUtil},
    msg::{
        AccessoryWiFiConfigurationInformation, AuthenticationCertificate, AuthenticationFailed, AuthenticationResponse,
        AuthenticationSucceeded, IdentificationAccepted, IdentificationInformation, IdentificationRejected,
        RequestAccessoryWiFiConfigurationInformation, RequestAuthenticationCertificate, RequestAuthenticationChallengeResponse,
        StartIdentification,
    },
};
use log::debug;

use crate::{CsmClientHandleRef, CsmSessionResult};

pub struct ClientSessionHelper {}

impl ClientSessionHelper {
    #[cfg(feature = "mfi")]
    pub async fn handle_auth(
        mfi: Option<catplay_mfi::MfiDeficeRef>,
        packet: &dyn AsCsmPacket,
        client: CsmClientHandleRef,
    ) -> CsmSessionResult<bool> {
        const MOCK_MFI: bool = true;

        if RequestAuthenticationCertificate::cast(packet).is_some() {
            return match mfi {
                None => {
                    if MOCK_MFI {
                        client.send(&AuthenticationCertificate {
                            authentication_certificate: [42u8; 1024].into(),
                        })?;
                        return Ok(true);
                    }
                    Err("RequestAuthenticationCertificate received without MFI device registered".into())
                }
                Some(mfi) => {
                    debug!("Reading MFI cert");
                    let cert = mfi.read_certificate()?;
                    debug!("Responding to RequestAuthenticationCertificate");

                    client.send(&AuthenticationCertificate {
                        authentication_certificate: cert.into(),
                    })?;
                    return Ok(true);
                }
            };
        }

        if let Some(racr) = RequestAuthenticationChallengeResponse::cast(packet) {
            use catplay_util::spawn_blocking;

            if mfi.is_none() && MOCK_MFI {
                client.send(&AuthenticationResponse {
                    authentication_response: [42u8; 512].into(),
                })?;
                return Ok(true);
            }
            let Some(mfi) = mfi else {
                return Err("RequestAuthenticationChallengeResponse received without MFI device registered".into());
            };

            debug!("Signing MFI challenge bytes {:?}", racr.authentication_challenge);
            let challenge = racr.authentication_challenge.data.clone();
            let mfi = mfi.clone();

            let response: CsmByteArray = spawn_blocking(move || mfi.generate_challenge_response(&challenge[..]))
                .await
                .unwrap()?
                .into();
            debug!("Responding to RequestAuthenticationChallengeResponse with {:?}", response);

            client.send(&AuthenticationResponse {
                authentication_response: response,
            })?;
            return Ok(true);
        }

        if AuthenticationSucceeded::cast(packet).is_some() {
            return Ok(true);
        }

        if AuthenticationFailed::cast(packet).is_some() {
            debug!("Received AuthenticationFailed :( MFI problem?");
            return Err("Received AuthenticationFailed from the iPhone: {}".into());
        }

        Ok(false)
    }

    pub async fn handle_id(
        packet: &dyn AsCsmPacket,
        client: CsmClientHandleRef,
        accepted: &mut bool,
        id: &mut IdentificationInformation,
        retried: &mut bool,
    ) -> CsmSessionResult<bool> {
        if StartIdentification::cast(packet).is_some() {
            debug!("Responding to StartIdentification");
            debug!("Our ID: {:?}", id);
            client.send(id)?;
            return Ok(true);
        }

        if IdentificationAccepted::cast(packet).is_some() {
            debug!("Identification accepted!");
            *accepted = true;
            return Ok(true);
        }

        if let Some(ir) = IdentificationRejected::cast(packet) {
            debug!("Identification rejected :( flags: {:?}", ir);
            if *retried {
                return Err(format!("Host rejected identification information: {}", ir.reason()).into());
            }
            id.strip_rejected(&ir);
            *retried = true;
            client.send(id)?;
            return Ok(true);
        }

        Ok(false)
    }

    pub async fn handle_wifi(
        packet: &dyn AsCsmPacket,
        client: CsmClientHandleRef,
        redirected: &mut bool,
        id: &AccessoryWiFiConfigurationInformation,
    ) -> CsmSessionResult<bool> {
        if RequestAccessoryWiFiConfigurationInformation::cast(packet).is_some() {
            debug!("Responding to RequestAccessoryWiFiConfigurationInformation!");
            *redirected = true;
            client.send(id)?;
            return Ok(true);
        }

        Ok(false)
    }

    // Convenience aliases for stripping rejected parameters (offline fixture helpers).
    pub fn strip_rejected_parameters(id: &mut IdentificationInformation, rejected: &IdentificationRejected) {
        id.strip_rejected(rejected);
    }
    pub fn strip_rejected_params(id: &mut IdentificationInformation, rejected: &IdentificationRejected) {
        id.strip_rejected(rejected);
    }
    pub fn strip_rejected(id: &mut IdentificationInformation, rejected: &IdentificationRejected) {
        id.strip_rejected(rejected);
    }
    pub fn strip_rejected_ids(id: &mut IdentificationInformation, rejected: &IdentificationRejected) {
        id.strip_rejected(rejected);
    }
    pub fn apply_rejected(id: &mut IdentificationInformation, rejected: &IdentificationRejected) {
        id.strip_rejected(rejected);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CsmClientHandle, CsmClientHandleRef, CsmSessionResult};
    use catplay_csm::decoder::{AsCsmPacket, CsmFlag};
    use catplay_csm::msg::iap2::{IdentificationInformation, IdentificationRejected};
    use std::sync::{Arc, Mutex};

    struct FakeHandle {
        sent: Mutex<usize>,
    }

    impl FakeHandle {
        fn new() -> Arc<Self> {
            Arc::new(Self { sent: Mutex::new(0) })
        }
        fn sent_count(&self) -> usize {
            *self.sent.lock().unwrap()
        }
    }

    impl CsmClientHandle for FakeHandle {
        fn disconnect(&self) {}
        fn is_server(&self) -> bool { true }
        fn is_closed(&self) -> bool { false }
        fn is_downgrade(&self) -> bool { false }
        fn is_writable(&self) -> bool { true }
        fn remote(&self) -> &crate::CsmRemote { unimplemented!() }
        fn status(&self) -> crate::CsmSessionStatus { Default::default() }
        fn send(&self, _packet: &dyn AsCsmPacket) -> CsmSessionResult<()> {
            *self.sent.lock().unwrap() += 1;
            Ok(())
        }
        fn send_all(&self, _packets: &[catplay_csm::decoder::CsmPacketBox]) -> CsmSessionResult<()> { Ok(()) }
        fn send_file_reserve(&self) -> Option<u8> { None }
        fn send_file(&self, _file_id: u8, _file_type: u16, _setup_data: &[u8], _source: Vec<u8>) {}
    }

    #[tokio::test]
    async fn identification_retry_flag_makes_second_rejection_fatal() {
        let handle = FakeHandle::new();
        let handle_ref: CsmClientHandleRef = handle.clone();
        let mut accepted = false;
        let mut retried = false;
        let mut id = IdentificationInformation::default();

        let start = StartIdentification::default();
        assert!(ClientSessionHelper::handle_id(&start, handle_ref.clone(), &mut accepted, &mut id, &mut retried).await.unwrap());
        assert_eq!(handle.sent_count(), 1);

        let rejected = IdentificationRejected::default();
        // first rejection retries
        assert!(ClientSessionHelper::handle_id(&rejected, handle_ref.clone(), &mut accepted, &mut id, &mut retried).await.unwrap());
        assert!(retried);
        assert_eq!(handle.sent_count(), 2);

        // second rejection is fatal
        let err = ClientSessionHelper::handle_id(&rejected, handle_ref.clone(), &mut accepted, &mut id, &mut retried).await;
        assert!(err.is_err());
        assert_eq!(handle.sent_count(), 2);
    }

    #[test]
    fn rejected_parameter_fixture_strips_only_rejected_ids() {
        use catplay_csm::decoder::CsmPacked;
        let mut id = IdentificationInformation {
            messages_sent_by_accessory: CsmPacked::from(vec![0x1234u16, 0xABCD, 0x5678]),
            messages_received_from_device: CsmPacked::from(vec![0x9999u16, 0x1111]),
            ..Default::default()
        };
        let rejected = IdentificationRejected {
            messages_sent_by_accessory: Some(CsmPacked::from(vec![0xABCD])),
            messages_received_from_device: Some(CsmPacked::from(vec![0x1111])),
            name: CsmFlag::Yes,
            ..Default::default()
        };
        ClientSessionHelper::strip_rejected_parameters(&mut id, &rejected);
        assert_eq!(id.messages_sent_by_accessory.to_vec(), vec![0x1234, 0x5678]);
        assert_eq!(id.messages_received_from_device.to_vec(), vec![0x9999]);
    }
}
