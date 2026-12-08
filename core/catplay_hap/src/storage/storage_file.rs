extern crate std;

use alloc::{format, string::String, sync::Arc, vec::Vec};

use std::{
    collections::HashMap,
    fs::File,
    io::{self, BufWriter, Read, Write},
    path::Path,
    sync::Mutex,
};

use log::{debug, error, info, warn};
use ring::{rand::SystemRandom, signature::Ed25519KeyPair};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{HomekitIdentity, HomekitStorageError, HomekitStorageRef};

use super::{HomekitStorage, PairingRevocation};
use tokio::sync::watch;

#[derive(Serialize, Deserialize, Clone)]
pub struct HomekitStorageFile {
    #[serde(skip)]
    keypair: Option<Arc<Ed25519KeyPair>>,
    keypair_pkcs8: Vec<u8>,

    device_id: Uuid,
    paired: Arc<Mutex<HashMap<Uuid, [u8; 32]>>>,
    // Runtime only: sender lifetime is one enrollment, not one UUID.
    #[serde(skip)]
    revocations: Arc<Mutex<HashMap<Uuid, watch::Sender<bool>>>>,

    #[serde(skip)]
    file_path: Option<String>,
}

impl HomekitIdentity for HomekitStorageFile {
    fn device_ed25519_keypair(&self) -> Arc<Ed25519KeyPair> {
        self.keypair.as_ref().cloned().unwrap()
    }

    fn device_id(&self) -> Uuid {
        self.device_id
    }
}

impl HomekitStorage for HomekitStorageFile {
    /// Find previously paired device (it's pubkey) by uuid
    fn find_paired_by_id(&self, id: &Uuid) -> Option<[u8; 32]> {
        let paired = self.paired.lock().unwrap();
        paired.get(id).cloned()
    }

    fn subscribe_revocation(&self, id: &Uuid, key: &[u8;32]) -> Option<PairingRevocation> {
        let paired = self.paired.lock().unwrap();
        if paired.get(id) != Some(key) { return None; }
        let mut revocations = self.revocations.lock().unwrap();
        Some(PairingRevocation(revocations.entry(*id).or_insert_with(|| watch::channel(false).0).subscribe()))
    }

    fn unpair(&self, id: &Uuid) -> Result<bool, HomekitStorageError> {
        let ret = {
            let mut paired = self.paired.lock().unwrap();
            let removed = paired.remove(id).is_some();
            if removed { self.revoke(id); }
            removed
        };
        // Release the pairing map before serializing it, also on file stores.
        self.flush()?;
        Ok(ret)
    }

    fn add_paired(&self, id: Uuid, key: [u8; 32]) -> Result<(), HomekitStorageError> {
        {
            let mut paired = self.paired.lock().unwrap();
            if paired.insert(id, key).is_some_and(|old| old != key) {
                self.revoke(&id);
            }
        }

        self.flush()
    }

    fn paired_ids(&self) -> Vec<Uuid> {
        let paired = self.paired.lock().unwrap();
        paired.keys().copied().collect()
    }

    fn flush(&self) -> Result<(), HomekitStorageError> {
        if let Some(file_path) = &self.file_path {
            let file = File::create(file_path.clone()).inspect_err(|err| debug!("Failed File::create {file_path}: {err:?}"))?;
            let mut writer = BufWriter::new(file);
            let data = postcard::to_stdvec(self).map_err(|e| io::Error::other(format!("{}", e)))?;
            writer
                .write_all(&data)
                .inspect_err(|err| debug!("Failed File::write_all {file_path}: {err:?}"))?;
        }

        Ok(())
    }
}

fn random_identity() -> (Uuid, Vec<u8>) {
    let rng = SystemRandom::new();

    let uuid = Uuid::new_v4();
    let keypair_pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng)
        .expect("failed to generate keypair")
        .as_ref()
        .to_vec();

    (uuid, keypair_pkcs8)
}

impl HomekitStorageFile {
    // Call with paired held, in the same lock order as subscription.
    fn revoke(&self, id: &Uuid) {
        if let Some(sender) = self.revocations.lock().unwrap().remove(id) {
            sender.send_replace(true);
        }
    }

    pub fn memory() -> HomekitStorageRef {
        Self::random_identity(None)
    }

    fn random_identity(file_path: Option<&str>) -> HomekitStorageRef {
        let (device_id, keypair_pkcs8) = random_identity();
        let keypair = Ed25519KeyPair::from_pkcs8(&keypair_pkcs8).expect("failed to parse keypair");

        let me = HomekitStorageFile {
            keypair_pkcs8,
            keypair: Some(Arc::new(keypair)),
            device_id,
            paired: Arc::new(Mutex::new(HashMap::new())),
            revocations: Default::default(),
            file_path: file_path.map(|s| s.into()),
        };

        Arc::new(me)
    }

    pub fn file(file_path: &str) -> Result<HomekitStorageRef, HomekitStorageError> {
        match Self::file_try(file_path) {
            Ok(v) => Ok(v),
            Err(err) => {
                error!("Recovering corrupted HomeKit storage! Error: {err:?}");
                let me = Self::random_identity(Some(file_path));
                warn!("Attempting HomeKit flush to disk now");
                me.flush()?;
                warn!("HomeKit recovered with new identity");
                Ok(me)
            }
        }
    }

    pub fn file_try(file_path: &str) -> Result<HomekitStorageRef, HomekitStorageError> {
        let path = Path::new(&file_path);
        if !path.exists() || path.metadata()?.len() == 0 {
            info!("Initializing HomeKit with random identity");
            let me = Self::random_identity(Some(file_path));
            me.flush()?;
            return Ok(me);
        }

        let mut file = File::open(file_path)?;
        let mut data = Vec::new();
        file.read_to_end(&mut data)?;

        let mut data: HomekitStorageFile = postcard::from_bytes(&data).map_err(|e| io::Error::other(format!("{}", e)))?;

        data.file_path = Some(file_path.into());
        data.keypair = Some(Arc::new(
            Ed25519KeyPair::from_pkcs8(&data.keypair_pkcs8).map_err(|e| io::Error::other(format!("failed to parse keypair: {e:?}")))?,
        ));

        Ok(Arc::new(data))
    }
}

#[cfg(test)]
mod tests {
    use catplay_tracing::logger::setup_test_logger;
    use uuid::Uuid;

    use crate::HomekitStorageFile;

    #[test]
    fn revocation_is_sticky_and_scoped_to_key() {
        let store = HomekitStorageFile::memory();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        store.add_paired(a, [1;32]).unwrap();
        store.add_paired(b, [2;32]).unwrap();
        let one = store.subscribe_revocation(&a, &[1;32]).unwrap();
        let two = store.subscribe_revocation(&a, &[1;32]).unwrap();
        let other = store.subscribe_revocation(&b, &[2;32]).unwrap();
        store.add_paired(a, [1;32]).unwrap();
        assert!(!one.revoked());
        store.add_paired(a, [3;32]).unwrap();
        store.add_paired(a, [1;32]).unwrap();
        assert!(one.revoked() && two.revoked());
        assert!(!other.revoked());
        assert!(store.subscribe_revocation(&a, &[3;32]).is_none());
        let fresh = store.subscribe_revocation(&a, &[1;32]).unwrap();
        assert!(!fresh.revoked());
        store.unpair(&a).unwrap();
        assert!(fresh.revoked());
        assert!(!other.revoked());
    }

    #[test]
    fn file_unpair_notifies_and_persists() {
        let path = std::env::temp_dir().join(format!("catplay-hap-{}.bin", Uuid::new_v4()));
        let path_str = path.to_str().unwrap();
        let store = HomekitStorageFile::file_try(path_str).unwrap();
        let peer = Uuid::new_v4();
        store.add_paired(peer, [1;32]).unwrap();
        let watch = store.subscribe_revocation(&peer, &[1;32]).unwrap();
        assert!(store.unpair(&peer).unwrap());
        assert!(watch.revoked());
        let reopened = HomekitStorageFile::file_try(path_str).unwrap();
        assert!(reopened.find_paired_by_id(&peer).is_none());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn test_serialize() {
        setup_test_logger(true);

        let storage = HomekitStorageFile::file("/tmp/homekit_test.bin").unwrap();
        let key: [u8; 32] = [1u8; 32];

        let uuid = storage.device_id();
        let peer = Uuid::new_v4();
        storage.add_paired(peer, key).unwrap();
        storage.flush().unwrap();

        let storage = HomekitStorageFile::file("/tmp/homekit_test.bin").unwrap();
        assert_eq!(storage.device_id(), uuid);
        assert_eq!(storage.find_paired_by_id(&peer), Some(key))
    }
}
