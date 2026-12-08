use super::VerifyOnlyPeer;
use std::sync::Arc;
use uuid::Uuid;

use bytes::BytesMut;
use catplay_fairplay::{FairPlayError, FairPlaySession};
use catplay_hap::{HomekitStorage, HomekitStorageRef, auth_setup::MfiSapError};
use catplay_hap::{
    auth_setup::MfiSapSession,
    pair_setup::{CARPLAY_MAGIC_PIN, PairSetup},
    pair_verify::PairVerify,
};
use catplay_mfi::MfiDeficeRef;

use catplay_util::spawn_blocking;
use log::{debug, error, trace};

use crate::rtsp_frame::{HttpHeader, HttpStatus, RtspError, RtspMethod, RtspRequest, RtspResponse, RtspResult};

pub enum PairingStateRx {
    PairSetup,
    PairVerify,

    PendingEncrypt { key: [u8; 32] },
    Encrypted { key: [u8; 32] },
}

pub struct PairingHelperRx {
    pub pair_setup_session: Option<PairSetup>,
    pub pair_verify_session: Option<PairVerify>,
    pub auth_setup_session: MfiSapSession,
    pub state: PairingStateRx,

    pub homekit: HomekitStorageRef,
    pub mfi: Option<MfiDeficeRef>,
    pub fairplay: FairPlaySession,

    verified_controller: Option<(Uuid, [u8; 32])>,
    verify_only: Option<VerifyOnlyPeer>,
    expected_key: Option<[u8; 32]>,

    pub mirror_audio_key: Option<[u8; 16]>,
    pub mirror_audio_iv: Option<[u8; 16]>,
}

impl PairingHelperRx {
    pub fn new(homekit: Arc<dyn HomekitStorage>, mfi: Option<MfiDeficeRef>) -> Self {
        Self {
            pair_setup_session: None,
            pair_verify_session: None,
            auth_setup_session: MfiSapSession::server(),
            state: PairingStateRx::PairSetup,
            homekit,
            mfi,

            verified_controller: None,
            verify_only: None,
            expected_key: None,
            mirror_audio_iv: None,
            mirror_audio_key: None,
            fairplay: FairPlaySession::default(),
        }
    }

    /// An explicit opt-in for pre-enrolled mirroring. Use a dedicated
    /// mirroring HomeKit store; this must not enroll or trust a CarPlay
    /// controller merely because it uses the same network.
    pub fn new_verify_only(homekit: HomekitStorageRef, expected: Uuid) -> RtspResult<Self> {
        let key = homekit
            .find_paired_by_id(&expected)
            .ok_or(HttpStatus::Forbidden)?;
        Self::new_verify_only_pinned(homekit, expected, key)
    }

    /// Use the original enrollment snapshot, not a replacement key read
    /// when accepting a new control connection.
    pub fn new_verify_only_pinned(homekit: HomekitStorageRef, expected: Uuid, key: [u8; 32]) -> RtspResult<Self> {
        if homekit.find_paired_by_id(&expected) != Some(key) {
            return Err(HttpStatus::Forbidden.into());
        }
        let policy = VerifyOnlyPeer::new(*expected.as_bytes()).ok_or(RtspError::ProtocolViolation("nil controller id"))?;
        let mut helper = Self::new(homekit, None);
        helper.verify_only = Some(policy);
        helper.expected_key = Some(key);
        Ok(helper)
    }

    pub fn is_verify_only(&self) -> bool {
        self.verify_only.is_some()
    }

    /// Available only once successful PairVerify has transitioned the
    /// control connection to encrypted mode. Never infer identity from IP.
    pub fn verified_controller(&self) -> Option<Uuid> {
        self.verified_identity().map(|(id, _)| id)
    }

    pub(crate) fn verified_identity(&self) -> Option<(Uuid, [u8; 32])> {
        if !matches!(self.state, PairingStateRx::Encrypted { .. }) || self.verify_only.as_ref().is_some_and(|p| !p.verified()) {
            return None;
        }
        let (id, verified_key) = self.verified_controller?;
        // Reject removal or replacement of the cryptographically verified
        // key, not just a change in controller identifier.
        let current_key = self.homekit.find_paired_by_id(&id)?;
        if verified_key != current_key || self.expected_key.is_some_and(|key| key != current_key) {
            return None;
        }
        Some((id, verified_key))
    }

    pub fn transition_pending_to_encrypted(&mut self) -> Option<[u8; 32]> {
        if self.verify_only.as_ref().is_some_and(|p| !p.verified()) {
            return None;
        }
        if let PairingStateRx::PendingEncrypt { key } = self.state {
            if let Some(expected_key) = self.expected_key
                && self
                    .verified_controller
                    .and_then(|(id, _)| self.homekit.find_paired_by_id(&id))
                    != Some(expected_key)
            {
                if let Some(policy) = self.verify_only.as_mut() {
                    policy.reject();
                }
                self.verified_controller = None;
                self.state = PairingStateRx::PairSetup;
                return None;
            }
            self.state = PairingStateRx::Encrypted { key };
            Some(key)
        } else {
            None
        }
    }

    /// Shared secret - result of /pair-verify
    pub fn shared_secret(&self) -> Option<[u8; 32]> {
        if self.verify_only.is_some() && self.verified_controller().is_none() {
            return None;
        }
        if let PairingStateRx::Encrypted { key } = self.state {
            Some(key)
        } else {
            None
        }
    }

    /// AES session keys - result of /auth-setup or /fp-setup combined with initial setup
    pub fn aes_keys(&self) -> Option<([u8; 16], [u8; 16])> {
        if let Some(key) = self.mirror_audio_key
            && let Some(iv) = self.mirror_audio_iv
        {
            return Some((key, iv));
        }

        None
    }

    pub fn decrypt_fairplay_key(&mut self, key: &[u8], iv: &[u8; 16]) -> Result<(), FairPlayError> {
        match self.fairplay.decrypt_audio_key(key) {
            Ok(v) => {
                self.mirror_audio_key.replace(v);
                self.mirror_audio_iv.replace(*iv);
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    pub fn decrypt_mfi_sap_key(&mut self, key: &[u8], iv: &[u8; 16]) -> Result<(), MfiSapError> {
        match self.auth_setup_session.xcrypt_audio_key(key) {
            Ok(v) => {
                self.mirror_audio_key.replace(v);
                self.mirror_audio_iv.replace(*iv);
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    pub fn allow_unpaired(&mut self, req: &RtspRequest) -> bool {
        let url = &req.url;
        if let Some(policy) = self.verify_only.as_ref() {
            if policy.awaiting() {
                return req.method == RtspMethod::Post && url == "/pair-verify";
            }
            let verified = self.verified_controller().is_some();
            if !verified {
                // Once observed, revocation is terminal even if an owner
                // subsequently enrolls the same key again.
                self.verify_only.as_mut().expect("policy present").reject();
                self.verified_controller = None;
            }
            return verified;
        }
        let allow_unpaired = req.method == RtspMethod::Post && (url == "/pair-setup" || url == "/pair-verify" || url == "/auth-setup");

        allow_unpaired || matches!(self.state, PairingStateRx::Encrypted { .. })
    }

    pub async fn respond_pair_setup(&mut self, req: &RtspRequest, resp: &mut RtspResponse) -> RtspResult<()> {
        if self.verify_only.is_some() {
            return Err(HttpStatus::Forbidden.into());
        }
        if !matches!(self.state, PairingStateRx::PairSetup) {
            return Err(HttpStatus::NotAcceptable)?;
        }

        self.pair_verify_session.take(); // Reset pair-verify if there is a state leftover

        let session = self
            .pair_setup_session
            .take()
            .unwrap_or_else(|| PairSetup::server(CARPLAY_MAGIC_PIN));
        resp.set_header(HttpHeader::ContentType, "application/pairing+tlv8");

        let payload = req.payload.clone();
        let homekit = self.homekit.clone();
        let ret = spawn_blocking(move || session.handle(&*homekit, &payload)).await;
        let Ok(ret) = ret else {
            return Err(HttpStatus::InternalServerError)?;
        };

        match ret {
            Err((err, payload)) => {
                debug!("pair_setup err: {err}");
                resp.payload = BytesMut::from(&payload[..]);
                // Resets pair-setup session by removing state
                resp.status = HttpStatus::Ok
            }
            Ok((session, payload)) => {
                trace!("pair_setup ok: {session:?}");
                resp.payload = BytesMut::from(&payload[..]);

                match session {
                    PairSetup::Finished { device_pairing_id } => {
                        self.state = PairingStateRx::PairVerify;
                        debug!("Pairing complete! Remote id: {device_pairing_id}");
                    }
                    _ => {
                        // Continue session
                        self.pair_setup_session.replace(session);
                    }
                }

                resp.status = HttpStatus::Ok
            }
        }

        Ok(())
    }

    pub async fn respond_pair_verify(&mut self, req: &RtspRequest, resp: &mut RtspResponse) -> RtspResult<()> {
        if self.verify_only.as_ref().is_some_and(|p| !p.awaiting()) {
            return Err(HttpStatus::Forbidden.into());
        }
        if !matches!(self.state, PairingStateRx::PairSetup | PairingStateRx::PairVerify) {
            return Err(HttpStatus::NotAcceptable)?;
        }

        let session = self
            .pair_verify_session
            .take()
            .map_or_else(PairVerify::server, Ok);

        let Ok(session) = session else {
            return Err(HttpStatus::InternalServerError)?;
        };

        resp.set_header(HttpHeader::ContentType, "application/pairing+tlv8");

        let payload = req.payload.clone();
        let homekit = self.homekit.clone();
        let ret = spawn_blocking(move || session.handle(&*homekit, &payload)).await;
        let Ok(ret) = ret else {
            return Err(HttpStatus::InternalServerError)?;
        };

        match ret {
            Err((err, payload)) => {
                // Resets pair-verify session by removing state. A restricted
                // mirror must establish a new connection to retry.
                if let Some(policy) = self.verify_only.as_mut() {
                    policy.reject();
                }
                debug!("pair_verify err: {err}");
                resp.payload = BytesMut::from(&payload[..]);
                resp.status = HttpStatus::Ok;
            }
            Ok((session, payload)) => {
                trace!("pair_verify step completed");
                resp.payload = BytesMut::from(&payload[..]);

                match session {
                    PairVerify::Finish {
                        device_pairing_id,
                        device_pubkey,
                        shared_secret,
                    } => {
                        if let Some(policy) = self.verify_only.as_mut() {
                            if Some(device_pubkey) != self.expected_key
                                || self.homekit.find_paired_by_id(&device_pairing_id) != self.expected_key
                                || !policy.confirm(*device_pairing_id.as_bytes())
                            {
                                policy.reject();
                                resp.payload.clear();
                                return Err(HttpStatus::Forbidden.into());
                            }
                        }
                        self.verified_controller = Some((device_pairing_id, device_pubkey));
                        debug!("pending connection encrypt after pair verify");
                        self.state = PairingStateRx::PendingEncrypt { key: shared_secret };
                    }
                    _ => {
                        // Continue session
                        self.pair_verify_session.replace(session);
                    }
                }

                resp.status = HttpStatus::Ok
            }
        }

        Ok(())
    }

    pub async fn respond_auth_setup(&mut self, req: &RtspRequest, resp: &mut RtspResponse) -> RtspResult<()> {
        if self.verify_only.is_some() {
            return Err(HttpStatus::Forbidden.into());
        }
        let mfi = self.mfi.clone();
        let Some(mfi) = mfi else {
            return Err(HttpStatus::NotImplemented)?;
        };

        let session = MfiSapSession::server();

        resp.set_header(HttpHeader::ContentType, "application/octet-stream");

        let payload = req.payload.clone();
        let ret = spawn_blocking(move || session.handle(mfi, &payload)).await;
        let Ok(ret) = ret else {
            return Err(HttpStatus::InternalServerError)?;
        };

        match ret {
            Err(err) => {
                error!("AuthSetup error, is MFi chip connected?: {err}");
                resp.payload = err.as_bytes().into();
                resp.status = HttpStatus::InternalServerError;
            }
            Ok((session, data)) => {
                trace!("auth_setup ok: {data:?}");
                resp.payload = BytesMut::from(&data[..]);
                resp.status = HttpStatus::Ok;
                self.auth_setup_session = session;
            }
        }

        Ok(())
    }

    pub fn respond_fp_setup(&mut self, req: &RtspRequest, resp: &mut RtspResponse) -> RtspResult<()> {
        if self.verify_only.is_some() && self.verified_controller().is_none() {
            return Err(HttpStatus::Forbidden.into());
        }
        let reply = self
            .fairplay
            .respond(&req.payload)
            .map_err(|err| RtspError::ProtocolViolationString(format!("invalid FairPlay handshake: {err}")))?;
        resp.payload = reply.as_slice().into();
        resp.set_header(HttpHeader::ContentType, "application/octet-stream");
        Ok(())
    }
}

#[cfg(test)]
mod verified_mirror_tests {
    use super::*;
    use catplay_hap::HomekitStorageFile;

    fn public_key(store: &dyn HomekitStorage) -> [u8; 32] {
        let hex = store.public_key_as_hex();
        let mut out = [0; 32];
        for (i, b) in out.iter_mut().enumerate() {
            *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
        }
        out
    }
    fn enroll(a: &dyn HomekitStorage, b: &dyn HomekitStorage) {
        a.add_paired(b.device_id(), public_key(b)).unwrap();
        b.add_paired(a.device_id(), public_key(a)).unwrap();
    }
    async fn start_verify(helper: &mut PairingHelperRx, controller: &dyn HomekitStorage) -> Vec<u8> {
        let (client, m1) = PairVerify::client().unwrap();
        let req = RtspRequest::post("/pair-verify", BytesMut::from(m1.as_slice()));
        let mut resp = RtspResponse::new(None, HttpStatus::Ok);
        helper.respond_pair_verify(&req, &mut resp).await.unwrap();
        let (_, m3) = client.handle(controller, &resp.payload).unwrap();
        m3
    }
    async fn finish_verify(helper: &mut PairingHelperRx, m3: &[u8]) -> RtspResult<()> {
        let req = RtspRequest::post("/pair-verify", BytesMut::from(m3));
        let mut resp = RtspResponse::new(None, HttpStatus::Ok);
        helper.respond_pair_verify(&req, &mut resp).await
    }

    #[tokio::test]
    async fn actual_pair_verify_retains_identity_and_detects_revocation() {
        let server = HomekitStorageFile::memory();
        let client = HomekitStorageFile::memory();
        enroll(&*server, &*client);
        let id = client.device_id();
        let mut helper = PairingHelperRx::new_verify_only(server.clone(), id).unwrap();
        let req = RtspRequest::new(RtspMethod::Setup, "rtsp://fixture");
        assert!(!helper.allow_unpaired(&req));
        let m3 = start_verify(&mut helper, &*client).await;
        finish_verify(&mut helper, &m3).await.unwrap();
        assert_eq!(helper.verified_controller(), None);
        assert!(helper.transition_pending_to_encrypted().is_some());
        assert_eq!(helper.verified_controller(), Some(id));
        assert!(helper.allow_unpaired(&req));
        server.unpair(&id).unwrap();
        assert_eq!(helper.verified_controller(), None);
        assert!(!helper.allow_unpaired(&req));
        server.add_paired(id, public_key(&*client)).unwrap();
        assert!(!helper.allow_unpaired(&req));
        assert!(helper.shared_secret().is_none());
    }

    #[tokio::test]
    async fn pinned_key_rejects_replacement_before_encryption() {
        let server = HomekitStorageFile::memory();
        let client = HomekitStorageFile::memory();
        enroll(&*server, &*client);
        let id = client.device_id();
        let key = public_key(&*client);
        let mut helper = PairingHelperRx::new_verify_only_pinned(server.clone(), id, key).unwrap();
        let m3 = start_verify(&mut helper, &*client).await;
        finish_verify(&mut helper, &m3).await.unwrap();
        server.add_paired(id, [0x91; 32]).unwrap();
        assert!(PairingHelperRx::new_verify_only_pinned(server.clone(), id, key).is_err());
        assert!(helper.transition_pending_to_encrypted().is_none());
        assert!(helper.verified_controller().is_none());
    }

    #[tokio::test]
    async fn actual_other_paired_controller_cannot_claim_mirror() {
        let server = HomekitStorageFile::memory();
        let allowed = HomekitStorageFile::memory();
        let other = HomekitStorageFile::memory();
        enroll(&*server, &*allowed);
        enroll(&*server, &*other);
        let mut helper = PairingHelperRx::new_verify_only(server, allowed.device_id()).unwrap();
        let m3 = start_verify(&mut helper, &*other).await;
        assert_eq!(finish_verify(&mut helper, &m3).await, Err(HttpStatus::Forbidden.into()));
        assert!(helper.transition_pending_to_encrypted().is_none());
        assert_eq!(helper.verified_controller(), None);
        let req = RtspRequest::post("/pair-verify", BytesMut::new());
        assert!(!helper.allow_unpaired(&req));
    }

    #[tokio::test]
    async fn verify_only_rejects_enrollment_and_auth_setup() {
        let server = HomekitStorageFile::memory();
        let client = HomekitStorageFile::memory();
        assert!(PairingHelperRx::new_verify_only(server.clone(), client.device_id()).is_err());
        enroll(&*server, &*client);
        let mut helper = PairingHelperRx::new_verify_only(server, client.device_id()).unwrap();
        let mut resp = RtspResponse::new(None, HttpStatus::Ok);
        let req = RtspRequest::post("/pair-setup", BytesMut::new());
        assert!(helper.respond_pair_setup(&req, &mut resp).await.is_err());
        let req = RtspRequest::post("/auth-setup", BytesMut::new());
        assert!(helper.respond_auth_setup(&req, &mut resp).await.is_err());
        let req = RtspRequest::post("/fp-setup", BytesMut::new());
        assert!(helper.respond_fp_setup(&req, &mut resp).is_err());
    }
}
