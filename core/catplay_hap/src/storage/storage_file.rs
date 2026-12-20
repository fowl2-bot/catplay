extern crate std;

use alloc::{format, string::String, sync::Arc, vec::Vec};

use std::{
    collections::HashMap,
    fs::File,
    io::{self, BufWriter, Write},
    path::Path,
    sync::Mutex,
};

use crate::Ed25519KeyPair;
use log::{debug, error, info, warn};
use postcard::{
    de_flavors::{Flavor as _, Slice},
    ser_flavors::{ExtendFlavor, Flavor as _},
};
use uuid::Uuid;

use crate::{HomekitIdentity, HomekitStorageError, HomekitStorageRef};

use super::{HomekitStorage, PairingRevocation};
use tokio::sync::watch;

#[derive(Clone)]
pub struct HomekitStorageFile {
    keypair: Option<Arc<Ed25519KeyPair>>,
    keypair_pkcs8: Vec<u8>,

    device_id: Uuid,
    paired: Arc<Mutex<HashMap<Uuid, [u8; 32]>>>,
    // Runtime only: sender lifetime is one enrollment, not one UUID.
    revocations: Arc<Mutex<HashMap<Uuid, watch::Sender<bool>>>>,

    file_path: Option<String>,
}

fn read_length(input: &mut Slice<'_>) -> postcard::Result<usize> {
    let mut length = 0;
    for shift in (0..usize::BITS).step_by(7) {
        let byte = input.pop()?;
        let part = usize::from(byte & 0x7f);
        if part > (usize::MAX >> shift) {
            return Err(postcard::Error::DeserializeBadVarint);
        }
        length |= part << shift;
        if byte & 0x80 == 0 {
            return Ok(length);
        }
    }
    Err(postcard::Error::DeserializeBadVarint)
}

fn read_uuid(input: &mut Slice<'_>) -> postcard::Result<Uuid> {
    let len = read_length(input)?;
    Uuid::from_slice(input.try_take_n(len)?).map_err(|_| postcard::Error::DeserializeBadEncoding)
}

fn write_length(output: &mut ExtendFlavor<Vec<u8>>, mut len: usize) -> postcard::Result<()> {
    while len >= 128 {
        output.try_push((len as u8 & 0x7f) | 0x80)?;
        len >>= 7;
    }
    output.try_push(len as u8)
}

fn write_bytes(output: &mut ExtendFlavor<Vec<u8>>, bytes: &[u8]) -> postcard::Result<()> {
    write_length(output, bytes.len())?;
    output.try_extend(bytes)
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

    fn subscribe_revocation(&self, id: &Uuid, key: &[u8; 32]) -> Option<PairingRevocation> {
        let paired = self.paired.lock().unwrap();
        if paired.get(id) != Some(key) {
            return None;
        }
        let mut revocations = self.revocations.lock().unwrap();
        Some(PairingRevocation(
            revocations
                .entry(*id)
                .or_insert_with(|| watch::channel(false).0)
                .subscribe(),
        ))
    }

    fn unpair(&self, id: &Uuid) -> Result<bool, HomekitStorageError> {
        let ret = {
            let mut paired = self.paired.lock().unwrap();
            let removed = paired.remove(id).is_some();
            if removed {
                self.revoke(id);
            }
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
            // Hold the pairing lock until the write completes to serialize flushes.
            let paired = self.paired.lock().unwrap();
            let data = self.encode(&paired).map_err(io::Error::other)?;
            let file = File::create(file_path).inspect_err(|err| debug!("Failed File::create {file_path}: {err:?}"))?;
            let mut writer = BufWriter::new(file);
            writer
                .write_all(&data)
                .and_then(|()| writer.flush())
                .inspect_err(|err| debug!("Failed File::write_all {file_path}: {err:?}"))?;
        }

        Ok(())
    }
}

fn random_identity() -> (Uuid, Vec<u8>) {
    let uuid = Uuid::new_v4();
    let keypair_pkcs8 = Ed25519KeyPair::generate_pkcs8()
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

    // The old Serde layout is a length-prefixed PKCS#8 blob, a binary UUID
    // encoded as length-prefixed bytes, then a map count and UUID/public-key
    // entries. Public keys are fixed arrays with no length prefix.
    fn decode(bytes: &[u8]) -> postcard::Result<Self> {
        let mut input = Slice::new(bytes);
        let keypair_len = read_length(&mut input)?;
        let keypair_pkcs8 = input.try_take_n(keypair_len)?.to_vec();
        let device_id = read_uuid(&mut input)?;
        let count = read_length(&mut input)?;
        let mut paired = HashMap::new();
        for _ in 0..count {
            let id = read_uuid(&mut input)?;
            let key = input.try_take_n(32)?.try_into().unwrap();
            paired.insert(id, key);
        }

        Ok(Self {
            keypair: None,
            keypair_pkcs8,
            device_id,
            paired: Arc::new(Mutex::new(paired)),
            revocations: Default::default(),
            file_path: None,
        })
    }

    fn encode(&self, paired: &HashMap<Uuid, [u8; 32]>) -> postcard::Result<Vec<u8>> {
        let mut output = ExtendFlavor::new(Vec::new());
        write_bytes(&mut output, &self.keypair_pkcs8)?;
        write_bytes(&mut output, self.device_id.as_bytes())?;
        write_length(&mut output, paired.len())?;
        for (id, key) in paired {
            write_bytes(&mut output, id.as_bytes())?;
            output.try_extend(key)?;
        }
        output.finalize()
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
        let path = Path::new(file_path);
        if !path.exists() || path.metadata()?.len() == 0 {
            info!("Initializing HomeKit with random identity");
            let me = Self::random_identity(Some(file_path));
            me.flush()?;
            return Ok(me);
        }

        let bytes = std::fs::read(path)?;
        let mut data = Self::decode(&bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;

        data.file_path = Some(file_path.into());
        data.keypair = Some(Arc::new(
            Ed25519KeyPair::from_pkcs8(&data.keypair_pkcs8).map_err(|e| io::Error::other(format!("failed to parse keypair: {e:?}")))?,
        ));

        Ok(Arc::new(data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};

    // Generated with the old HomekitStorageFile Serde derives and postcard::to_stdvec.
    // The identity uses a synthetic seed and the legacy explicit PKCS#8 public-key tag.
    const LEGACY_FILE: &[u8] = include_bytes!("../../tests/fixtures/homekit-storage-serde.postcard");
    const DEVICE_ID: Uuid = Uuid::from_u128(0x00112233_4455_4677_8899_aabbccddeeff);
    const PEER_ID: Uuid = Uuid::from_u128(0xfedcba98_7654_4321_8fed_cba987654321);

    #[derive(Serialize, Deserialize)]
    struct LegacyStorage {
        keypair_pkcs8: Vec<u8>,
        device_id: Uuid,
        paired: HashMap<Uuid, [u8; 32]>,
    }

    #[test]
    fn revocation_is_sticky_and_scoped_to_key() {
        let store = HomekitStorageFile::memory();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        store.add_paired(a, [1; 32]).unwrap();
        store.add_paired(b, [2; 32]).unwrap();
        let one = store.subscribe_revocation(&a, &[1; 32]).unwrap();
        let two = store.subscribe_revocation(&a, &[1; 32]).unwrap();
        let other = store.subscribe_revocation(&b, &[2; 32]).unwrap();
        store.add_paired(a, [1; 32]).unwrap();
        assert!(!one.revoked());
        store.add_paired(a, [3; 32]).unwrap();
        store.add_paired(a, [1; 32]).unwrap();
        assert!(one.revoked() && two.revoked());
        assert!(!other.revoked());
        assert!(store.subscribe_revocation(&a, &[3; 32]).is_none());
        let fresh = store.subscribe_revocation(&a, &[1; 32]).unwrap();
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
        store.add_paired(peer, [1; 32]).unwrap();
        let watch = store.subscribe_revocation(&peer, &[1; 32]).unwrap();
        assert!(store.unpair(&peer).unwrap());
        assert!(watch.revoked());
        let reopened = HomekitStorageFile::file_try(path_str).unwrap();
        assert!(reopened.find_paired_by_id(&peer).is_none());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn loads_and_preserves_a_file_written_by_serde() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("homekit.postcard");
        std::fs::write(&path, LEGACY_FILE).unwrap();
        let storage = HomekitStorageFile::file_try(path.to_str().unwrap()).unwrap();

        assert_eq!(storage.device_id(), DEVICE_ID);
        assert_eq!(
            storage.device_ed25519_keypair().public_key().as_ref(),
            Ed25519KeyPair::from_seed(&[7; 32]).public_key().as_ref(),
        );
        assert_eq!(storage.paired_ids(), [PEER_ID]);
        assert_eq!(storage.find_paired_by_id(&PEER_ID), Some(core::array::from_fn(|i| 255 - i as u8)));

        storage.flush().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), LEGACY_FILE);

        let new_peer = Uuid::from_u128(42);
        storage.add_paired(new_peer, [1; 32]).unwrap();
        assert!(storage.unpair(&PEER_ID).unwrap());

        let bytes = std::fs::read(&path).unwrap();
        let legacy: LegacyStorage = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(legacy.device_id, DEVICE_ID);
        assert_eq!(legacy.paired, HashMap::from([(new_peer, [1; 32])]));
    }

    #[test]
    fn reads_and_writes_multibyte_pair_counts() {
        let mut legacy: LegacyStorage = postcard::from_bytes(LEGACY_FILE).unwrap();
        legacy
            .paired
            .extend((0..127).map(|id| (Uuid::from_u128(id), [id as u8; 32])));
        let bytes = postcard::to_extend(&legacy, Vec::new()).unwrap();

        let storage = HomekitStorageFile::decode(&bytes).unwrap();
        let paired = storage.paired.lock().unwrap();
        assert_eq!(*paired, legacy.paired);
        let encoded = storage.encode(&paired).unwrap();
        let reread: LegacyStorage = postcard::from_bytes(&encoded).unwrap();
        assert_eq!(reread.paired, legacy.paired);
    }

    #[test]
    fn rejects_truncated_data_and_overflowing_lengths() {
        for len in 0..LEGACY_FILE.len() {
            assert!(HomekitStorageFile::decode(&LEGACY_FILE[..len]).is_err());
        }
        let oversized = [0xff; (usize::BITS as usize).div_ceil(7)];
        assert!(matches!(
            HomekitStorageFile::decode(&oversized),
            Err(postcard::Error::DeserializeBadVarint)
        ));
    }
}
