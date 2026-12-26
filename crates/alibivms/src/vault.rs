//! Seal local settings. Portable exports use the separate, explicit backup flow.
use anyhow::{Context, Result, ensure};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

const MAGIC: &[u8] = b"AlibiVMS-settings-v1\n";
static KEY: Mutex<Option<Key>> = Mutex::new(None);
static STORE_READY: AtomicBool = AtomicBool::new(false);
static STORE_INIT: Mutex<()> = Mutex::new(());

struct Key {
    local: bool,
    bytes: [u8; 32],
}

fn platform_store() -> keyring_core::Result<std::sync::Arc<keyring_core::api::CredentialStore>> {
    #[cfg(target_os = "macos")]
    let store: std::sync::Arc<keyring_core::api::CredentialStore> =
        apple_native_keyring_store::keychain::Store::new()?;
    #[cfg(target_os = "windows")]
    let store: std::sync::Arc<keyring_core::api::CredentialStore> =
        windows_native_keyring_store::Store::new()?;
    #[cfg(all(unix, not(target_os = "macos")))]
    let store: std::sync::Arc<keyring_core::api::CredentialStore> =
        zbus_secret_service_keyring_store::Store::new()?;
    #[cfg(any(unix, windows))]
    {
        Ok(store)
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err(keyring_core::Error::NoDefaultStore)
    }
}

fn ensure_store() -> Result<()> {
    if STORE_READY.load(Ordering::Acquire) {
        return Ok(());
    }
    let _guard = STORE_INIT.lock().unwrap_or_else(|e| e.into_inner());
    if STORE_READY.load(Ordering::Acquire) {
        return Ok(());
    }
    let store = platform_store()?;
    keyring_core::set_default_store(store);
    STORE_READY.store(true, Ordering::Release);
    Ok(())
}

fn entry() -> Result<keyring_core::Entry> {
    ensure_store()?;
    Ok(keyring_core::Entry::new(
        "io.github.alloylab.alibivms",
        "settings-v1",
    )?)
}

fn native(create: bool) -> Result<Key> {
    let entry = entry()?;
    let bytes = match entry.get_secret() {
        Ok(bytes) => bytes
            .try_into()
            .map_err(|_| anyhow::anyhow!("unexpected keyring entry length"))?,
        Err(keyring_core::Error::NoEntry) if create => {
            let bytes: [u8; 32] = rand::random();
            entry.set_secret(&bytes)?;
            ensure!(
                entry.get_secret()? == bytes,
                "keyring did not retain the settings key"
            );
            bytes
        }
        Err(e) => return Err(e.into()),
    };
    Ok(Key {
        bytes,
        local: false,
    })
}

fn local(create: bool) -> Result<Key> {
    let dir = crate::config::data_dir();
    let path = dir.join("settings.key");
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes
            .try_into()
            .map_err(|_| anyhow::anyhow!("invalid local settings key"))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => {
            std::fs::create_dir_all(dir)?;
            let bytes: [u8; 32] = rand::random();
            crate::config::write_private(&path, &bytes)?;
            bytes
        }
        Err(e) => return Err(e.into()),
    };
    Ok(Key { bytes, local: true })
}

pub fn local_key() -> bool {
    KEY.lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|k| k.local)
}

/// True when there is no usable secret store, as opposed to a store that is present but locked.
fn keyring_missing(err: &anyhow::Error) -> bool {
    err.chain().any(|e| {
        if let Some(error) = e.downcast_ref::<keyring_core::Error>() {
            // Store setup failures used to arrive as "platform secure storage" errors.
            // A locked store stays an unlock error so settings are not resealed locally.
            if matches!(
                error,
                keyring_core::Error::NoDefaultStore | keyring_core::Error::PlatformFailure(_)
            ) {
                return true;
            }
        }
        let text = e.to_string().to_ascii_lowercase();
        text.contains("no default store")
            || text.contains("not found")
            || text.contains("no storage")
            || text.contains("platform failure")
            || text.contains("platform secure storage")
    })
}

impl Drop for Key {
    fn drop(&mut self) {
        self.bytes.fill(0);
    }
}

impl Key {
    fn cipher(&self) -> LessSafeKey {
        LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &self.bytes).expect("32-byte key"))
    }

    fn seal(&self, mut data: Vec<u8>) -> Result<Vec<u8>> {
        let nonce: [u8; 12] = rand::random();
        let mut header = MAGIC.to_vec();
        header.push(u8::from(self.local));
        self.cipher()
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(&header),
                &mut data,
            )
            .map_err(|_| anyhow::anyhow!("could not encrypt settings"))?;
        header.extend(nonce);
        header.extend(data);
        Ok(header)
    }

    fn open(&self, data: &[u8]) -> Result<Vec<u8>> {
        let offset = MAGIC.len() + 1;
        ensure!(data.len() >= offset + 12, "incomplete protected settings");
        let nonce = Nonce::try_assume_unique_for_key(&data[offset..offset + 12]).unwrap();
        let mut body = data[offset + 12..].to_vec();
        let plain = self
            .cipher()
            .open_in_place(nonce, Aad::from(&data[..offset]), &mut body)
            .map_err(|_| {
                anyhow::anyhow!("cannot authenticate settings, original file preserved")
            })?;
        Ok(plain.to_vec())
    }
}

pub fn unlock(data: &[u8]) -> Result<Option<Vec<u8>>> {
    if !data.starts_with(MAGIC) {
        return Ok(None);
    }
    let key = match data.get(MAGIC.len()) {
        Some(0) => native(false).context("unlock the system keyring to open settings")?,
        Some(1) => local(false).context("cannot read the local settings key")?,
        _ => anyhow::bail!("unknown settings key source"),
    };
    let plain = key.open(data)?;
    // A settings file sealed with the fallback key moves to the keyring once that is available.
    let key = if key.local {
        match native(true) {
            Ok(native) => {
                let _ = std::fs::remove_file(crate::config::data_dir().join("settings.key"));
                native
            }
            Err(_) => key,
        }
    } else {
        key
    };
    *KEY.lock().unwrap_or_else(|e| e.into_inner()) = Some(key);
    Ok(Some(plain))
}

pub fn protect(data: Vec<u8>) -> Result<Vec<u8>> {
    let mut key = KEY.lock().unwrap_or_else(|e| e.into_inner());
    if key.is_none() {
        *key = Some(match native(true) {
            Ok(k) => k,
            Err(e) if keyring_missing(&e) => {
                tracing::warn!("System keyring unavailable, using private local settings key");
                local(true)?
            }
            Err(e) => return Err(e).context("unlock the system keyring to save settings"),
        });
    }
    key.as_ref().unwrap().seal(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_authenticated() {
        let key = Key {
            local: false,
            bytes: rand::random(),
        };
        let text = b"private settings";
        let mut data = key.seal(text.to_vec()).unwrap();
        assert!(!data.windows(text.len()).any(|x| x == text));
        assert_eq!(key.open(&data).unwrap(), text);
        assert_ne!(key.seal(text.to_vec()).unwrap(), data);
        *data.last_mut().unwrap() ^= 1;
        assert!(key.open(&data).is_err());
        assert!(key.open(&data[..10]).is_err());
    }
}
