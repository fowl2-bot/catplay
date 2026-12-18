use std::{error::Error, fs, path::Path, sync::Arc, thread::spawn};

use catplay_mfi::{
    MfiDeficeRef, MfiDevice, MfiDeviceI2C, MfiDeviceLocal,
    server::{MfiDeviceRemoteClient, MfiDeviceServer},
};
use log::info;
use uuid::Uuid;

use crate::AppConfig;

pub struct MfiManager {
    device: Option<Arc<dyn MfiDevice>>,
}

impl MfiManager {
    pub fn new() -> Self {
        Self { device: None }
    }

    fn cert_hash(&self, mfi: &Arc<dyn MfiDevice>) -> Result<Uuid, Box<dyn Error>> {
        let mfi_cert: Vec<u8> = mfi.read_certificate()?;
        Ok(Uuid::new_v5(&Uuid::NAMESPACE_DNS, &mfi_cert))
    }

    pub fn get_device(&self) -> Arc<dyn MfiDevice> {
        self.device.as_ref().unwrap().clone()
    }

    pub fn start(&mut self, config: &AppConfig) -> Result<(), Box<dyn Error>> {
        let local_files = config.persist_dir.as_deref().and_then(|dir| {
            let certificate = Path::new(dir).join("certificate.p7b");
            let identity = Path::new(dir).join("identity.pk8");
            (certificate.is_file() && identity.is_file()).then_some((certificate, identity))
        });

        let mfi: MfiDeficeRef = if let Some((certificate, identity)) = local_files {
            let certificate = fs::read(certificate)?;
            let identity = fs::read(identity)?;
            let device = MfiDeviceLocal::new(&certificate, &identity)?;
            info!("Using local MFi backend from persist_dir (certificate.p7b + identity.pk8)");
            Arc::new(device)
        } else if let Some(mfi_client) = &config.mfi.client {
            Arc::new(MfiDeviceRemoteClient::new(mfi_client.remote.clone())?)
        } else if let Some(mfi_i2c) = &config.mfi.i2c {
            Arc::new(MfiDeviceI2C::new(
                mfi_i2c.bus_offset,
                mfi_i2c.dev_addr, /*, Duration::from_millis(mfi_i2c.timeout_ms)*/
            )?)
        } else {
            return Err("mfi backend not defined".into());
        };

        if config.mfi.selftest {
            info!("Performing MFi self-test");
            let mfi_cert: Vec<u8> = mfi.read_certificate()?;
            let uuid = self.cert_hash(&mfi)?;

            info!("MFI booted cert size = {} hash = {}", mfi_cert.len(), uuid);
        }

        self.device.replace(mfi.clone());

        if let Some(mfi_server) = &config.mfi.server
            && mfi_server.enabled
        {
            info!("Starting MFI server on {}", mfi_server.bind.clone());

            let mut server = MfiDeviceServer::new(mfi_server.bind.clone(), mfi.clone());
            server
                .bind()
                .map_err(|err| format!("failed to bind mfi server: {}", err))?;
            spawn(move || server.listen());
            info!("MFI server is now running in background")
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
        sync::atomic::{AtomicUsize, Ordering},
    };

    use super::*;
    use crate::{MfiConfig, MfiConfigClient, MfiConfigI2C};

    /// Synthetic PKCS#8 fixture: P-256 scalar 1. No production credential is
    /// stored here, and the matching certificate bytes are an opaque fixture.
    fn synthetic_pk8() -> Vec<u8> {
        let mut der = vec![
            0x30, 0x41, 0x02, 0x01, 0x00, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48,
            0xce, 0x3d, 0x03, 0x01, 0x07, 0x04, 0x27, 0x30, 0x25, 0x02, 0x01, 0x01, 0x04, 0x20,
        ];
        der.extend_from_slice(&[0; 31]);
        der.push(1);
        der
    }

    const CERT: &[u8] = b"synthetic MFi certificate fixture";
    /// Loopback with a nonzero port is accepted at construction; the refused
    /// connection is only observed when the remote backend is actually used.
    const CLIENT: &str = "127.0.0.1:1";
    /// No /dev/i2c-9999 exists, so selecting this backend fails immediately.
    const UNOPENABLE_I2C: (u32, u8) = (9999, 0x10);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "catplay-mfi-manager-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn write(&self, name: &str, bytes: &[u8]) {
            fs::write(self.0.join(name), bytes).unwrap();
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn config(persist_dir: Option<&Path>, client: Option<&str>, i2c: Option<(u32, u8)>) -> AppConfig {
        AppConfig {
            persist_dir: persist_dir.map(|dir| dir.to_string_lossy().into_owned()),
            mfi: MfiConfig {
                client: client.map(|remote| MfiConfigClient { remote: remote.into() }),
                i2c: i2c.map(|(bus_offset, dev_addr)| MfiConfigI2C {
                    bus_offset,
                    dev_addr,
                    timeout_ms: 0,
                }),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn persist_dir_credentials_win_over_client_and_i2c() {
        let dir = TempDir::new("persist-first");
        dir.write("certificate.p7b", CERT);
        dir.write("identity.pk8", &synthetic_pk8());
        let mut manager = MfiManager::new();

        manager
            .start(&config(Some(dir.path()), Some(CLIENT), Some(UNOPENABLE_I2C)))
            .unwrap();

        // The local backend returns the fixture certificate verbatim. The
        // remote client would fail to connect, and I2C would fail to open.
        assert_eq!(manager.get_device().read_certificate().unwrap(), CERT);
    }

    #[test]
    fn client_wins_over_i2c_when_persist_dir_has_no_credentials() {
        let dir = TempDir::new("empty-persist");
        let mut manager = MfiManager::new();

        manager
            .start(&config(Some(dir.path()), Some(CLIENT), Some(UNOPENABLE_I2C)))
            .unwrap();

        // Ok already proves I2C was not selected: opening /dev/i2c-9999 fails.
        let err = manager.get_device().read_certificate().unwrap_err();
        assert!(matches!(err, catplay_mfi::MfiI2cError::Io(_)), "{err:?}");
    }

    #[test]
    fn partial_persist_dir_credentials_fall_through_to_client() {
        let dir = TempDir::new("partial-persist");
        // Presence of both files selects the local backend; one file alone
        // must not shadow a configured client.
        dir.write("certificate.p7b", CERT);
        let mut manager = MfiManager::new();

        manager
            .start(&config(Some(dir.path()), Some(CLIENT), None))
            .unwrap();

        assert!(manager.get_device().read_certificate().is_err());
    }

    #[test]
    fn i2c_is_the_last_backend() {
        let mut manager = MfiManager::new();

        let err = manager
            .start(&config(None, None, Some(UNOPENABLE_I2C)))
            .unwrap_err();

        assert!(err.to_string().contains("MFI I/O error"), "{err}");
    }

    #[test]
    fn missing_backend_is_an_error() {
        let err = MfiManager::new()
            .start(&config(None, None, None))
            .unwrap_err();

        assert_eq!(err.to_string(), "mfi backend not defined");
    }

    #[test]
    fn invalid_persist_identity_does_not_fall_back_to_client() {
        let dir = TempDir::new("invalid-persist");
        dir.write("certificate.p7b", CERT);
        dir.write("identity.pk8", b"not a PKCS#8 private key");
        let mut manager = MfiManager::new();

        let err = manager
            .start(&config(Some(dir.path()), Some(CLIENT), None))
            .unwrap_err();

        // The first matching backend owns the result: a broken local
        // credential must not silently downgrade to the remote signer.
        assert!(
            err.to_string()
                .contains("Invalid local MFi P-256 PKCS#8 private key"),
            "{err}"
        );
    }
}
