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

            debug!(
                "Signing MFI challenge ({} bytes)",
                racr.authentication_challenge.data.len()
            );
            let challenge = racr.authentication_challenge.data.clone();
            let mfi = mfi.clone();

            let response: CsmByteArray = spawn_blocking(move || mfi.generate_challenge_response(&challenge[..]))
                .await
                .unwrap()?
                .into();
            debug!(
                "Responding to RequestAuthenticationChallengeResponse with {} response bytes",
                response.data.len()
            );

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
            *retried = false;
            debug!("Sending identification information");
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
}



#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CsmClientHandle, CsmClientHandleRef, CsmSessionResult};
    use catplay_csm::decoder::{AsCsmPacket, CsmFlag, CsmPacked, CsmPacketRegistry};
    use catplay_csm::msg::iap2::{IdentificationAccepted, IdentificationInformation, IdentificationRejected, StartIdentification};
    use std::sync::{Arc, Mutex};

    struct FakeHandle {
        sent: Mutex<Vec<Vec<u8>>>,
    }

    impl FakeHandle {
        fn new() -> Arc<Self> {
            Arc::new(Self { sent: Mutex::new(Vec::new()) })
        }
        fn sent_count(&self) -> usize {
            self.sent.lock().unwrap().len()
        }
        fn last(&self) -> Vec<u8> {
            self.sent.lock().unwrap().last().cloned().unwrap()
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
        fn send(&self, packet: &dyn AsCsmPacket) -> CsmSessionResult<()> {
            let registry = CsmPacketRegistry::static_registry();
            let bytes = registry.encode(packet).expect("encode sent packet");
            self.sent.lock().unwrap().push(bytes);
            Ok(())
        }
        fn send_all(&self, _packets: &[catplay_csm::decoder::CsmPacketBox]) -> CsmSessionResult<()> { Ok(()) }
        fn send_file_reserve(&self) -> Option<u8> { None }
        fn send_file(&self, _file_id: u8, _file_type: u16, _setup_data: &[u8], _source: Vec<u8>) {}
    }

    fn decode<T>(bytes: &[u8]) -> T
    where
        T: catplay_csm::decoder::CsmPacket + catplay_csm::decoder::AsCsmPacket + Clone,
    {
        let registry = CsmPacketRegistry::static_registry();
        let pkt = registry.decode(bytes).expect("decode packet");
        T::cast(&pkt).expect("cast packet").clone()
    }

    #[tokio::test]
    async fn identification_retry_flag_makes_second_rejection_fatal() {
        let registry = CsmPacketRegistry::static_registry();
        let handle = FakeHandle::new();
        let handle_ref: CsmClientHandleRef = handle.clone();
        let mut accepted = false;
        let mut retried = false;
        let mut id = IdentificationInformation {
            name: Some("Name".into()),
            model_identifier: Some("Model".into()),
            messages_sent_by_accessory: CsmPacked::from(vec![0x1234u16, 0xABCD, 0x5678]),
            messages_received_from_device: CsmPacked::from(vec![0x9999u16]),
            ..Default::default()
        };

        let start = StartIdentification::default();
        assert!(ClientSessionHelper::handle_id(&start, handle_ref.clone(), &mut accepted, &mut id, &mut retried).await.unwrap());

        // Real decoded 0x1D03 rejection bitmap.
        let rejected_obj = IdentificationRejected {
            name: CsmFlag::Yes,
            messages_sent_by_accessory: Some(CsmPacked::from(vec![0xABCD])),
            ..Default::default()
        };
        let rejected_bytes = registry.encode(&rejected_obj).unwrap();
        let rejected = decode::<IdentificationRejected>(&rejected_bytes);

        // first rejection retries and re-sends 0x1D01
        assert!(ClientSessionHelper::handle_id(&rejected, handle_ref.clone(), &mut accepted, &mut id, &mut retried).await.unwrap());
        assert!(retried);
        assert_eq!(handle.sent_count(), 2);

        // inspect re-sent wire payload
        let resent: IdentificationInformation = decode(&handle.last());
        assert!(resent.name.is_none());
        assert_eq!(resent.model_identifier.as_deref(), Some("Model"));
        assert_eq!(resent.messages_sent_by_accessory.to_vec(), vec![0x1234, 0x5678]);
        assert_eq!(resent.messages_received_from_device.to_vec(), vec![0x9999]);

        // accepted 0x1D02
        let accepted_bytes = registry.encode(&IdentificationAccepted::default()).unwrap();
        let accepted_pkt = decode::<IdentificationAccepted>(&accepted_bytes);
        assert!(ClientSessionHelper::handle_id(&accepted_pkt, handle_ref.clone(), &mut accepted, &mut id, &mut retried).await.unwrap());
        assert!(accepted);

        // second rejection is fatal, no further send
        let err = ClientSessionHelper::handle_id(&rejected, handle_ref.clone(), &mut accepted, &mut id, &mut retried).await;
        assert!(err.is_err());
        assert_eq!(handle.sent_count(), 2);
    }

    #[test]
    fn rejected_parameter_fixture_strips_only_rejected_ids() {
        let mut id = IdentificationInformation {
            name: Some("Name".into()),
            model_identifier: Some("Model".into()),
            messages_sent_by_accessory: CsmPacked::from(vec![0x1234u16, 0xABCD, 0x5678]),
            messages_received_from_device: CsmPacked::from(vec![0x9999u16, 0x1111]),
            ..Default::default()
        };
        let rejected = IdentificationRejected {
            name: CsmFlag::Yes,
            messages_sent_by_accessory: Some(CsmPacked::from(vec![0xABCD])),
            messages_received_from_device: Some(CsmPacked::from(vec![0x1111])),
            ..Default::default()
        };
        id.strip_rejected(&rejected);
        assert!(id.name.is_none());
        assert_eq!(id.model_identifier.as_deref(), Some("Model"));
        assert_eq!(id.messages_sent_by_accessory.to_vec(), vec![0x1234, 0x5678]);
        assert_eq!(id.messages_received_from_device.to_vec(), vec![0x9999]);
    }
}
