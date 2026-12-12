//! Encryption and explicit platform-backed storage for credential vault keys.

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use ring::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
#[cfg(not(test))]
use std::sync::Arc;
use zeroize::Zeroize;

const KEY_BYTES: usize = 32;
const NONCE_BYTES: usize = 12;
const VAULT_FORMAT: &str = "rejentt-credential-vault";
const LEGACY_VAULT_FORMAT: &str = "krypper-credential-vault";
const VAULT_VERSION: u8 = 1;
#[cfg(not(test))]
const KEYRING_SERVICE: &str = "com.rejentt.credential-vault";
#[cfg(not(test))]
const LEGACY_KEYRING_SERVICE: &str = "com.krypper.credential-vault";

#[derive(Debug)]
pub(super) enum VaultError {
    Unavailable,
    MissingKey,
    InvalidKey,
    InvalidEnvelope,
    UnsupportedVersion,
    AuthenticationFailed,
    RandomSourceUnavailable,
}

/// Owns secret bytes and clears the allocation when dropped.
pub(super) struct SecretBytes(Vec<u8>);

impl SecretBytes {
    pub(super) fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    pub(super) fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for SecretBytes {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CredentialsEnvelope {
    format: String,
    version: u8,
    key_reference: String,
    nonce: String,
    ciphertext: String,
}

impl CredentialsEnvelope {
    pub(super) fn parse(bytes: &[u8]) -> Result<Self, VaultError> {
        let envelope: Self =
            serde_json::from_slice(bytes).map_err(|_| VaultError::InvalidEnvelope)?;
        if envelope.format != VAULT_FORMAT && envelope.format != LEGACY_VAULT_FORMAT {
            return Err(VaultError::InvalidEnvelope);
        }
        if envelope.version != VAULT_VERSION {
            return Err(VaultError::UnsupportedVersion);
        }
        if !uuid::Uuid::parse_str(&envelope.key_reference)
            .is_ok_and(|reference| reference.to_string() == envelope.key_reference)
        {
            return Err(VaultError::InvalidEnvelope);
        }
        Ok(envelope)
    }

    pub(super) fn key_reference(&self) -> &str {
        &self.key_reference
    }

    pub(super) fn needs_identity_migration(&self) -> bool {
        self.format != VAULT_FORMAT
    }

    pub(super) fn nonce_and_ciphertext(&self) -> Result<(Vec<u8>, Vec<u8>), VaultError> {
        let nonce = BASE64
            .decode(&self.nonce)
            .map_err(|_| VaultError::InvalidEnvelope)?;
        let ciphertext = BASE64
            .decode(&self.ciphertext)
            .map_err(|_| VaultError::InvalidEnvelope)?;
        if nonce.len() != NONCE_BYTES || ciphertext.len() < aead::AES_256_GCM.tag_len() {
            return Err(VaultError::InvalidEnvelope);
        }
        Ok((nonce, ciphertext))
    }
}

pub(super) fn create_key() -> Result<SecretBytes, VaultError> {
    let mut key = SecretBytes::new(vec![0_u8; KEY_BYTES]);
    SystemRandom::new()
        .fill(&mut key.0)
        .map_err(|_| VaultError::RandomSourceUnavailable)?;
    Ok(key)
}

pub(super) fn create_nonce() -> Result<SecretBytes, VaultError> {
    let mut nonce = SecretBytes::new(vec![0_u8; NONCE_BYTES]);
    SystemRandom::new()
        .fill(&mut nonce.0)
        .map_err(|_| VaultError::RandomSourceUnavailable)?;
    Ok(nonce)
}

pub(super) fn encrypt(
    key: &[u8],
    key_reference: &str,
    nonce: &[u8],
    plaintext: SecretBytes,
) -> Result<CredentialsEnvelope, VaultError> {
    encrypt_with_format(VAULT_FORMAT, key, key_reference, nonce, plaintext)
}

pub(super) fn encrypt_with_format(
    format: &str,
    key: &[u8],
    key_reference: &str,
    nonce: &[u8],
    mut plaintext: SecretBytes,
) -> Result<CredentialsEnvelope, VaultError> {
    if key.len() != KEY_BYTES || nonce.len() != NONCE_BYTES {
        return Err(VaultError::InvalidKey);
    }
    let unbound = UnboundKey::new(&aead::AES_256_GCM, key).map_err(|_| VaultError::InvalidKey)?;
    let key = LessSafeKey::new(unbound);
    let nonce_encoded = BASE64.encode(nonce);
    let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| VaultError::InvalidEnvelope)?;
    let associated_data = associated_data(format, key_reference);
    key.seal_in_place_append_tag(
        nonce,
        Aad::from(associated_data.as_slice()),
        &mut plaintext.0,
    )
    .map_err(|_| VaultError::InvalidEnvelope)?;
    Ok(CredentialsEnvelope {
        format: format.to_owned(),
        version: VAULT_VERSION,
        key_reference: key_reference.to_owned(),
        nonce: nonce_encoded,
        ciphertext: BASE64.encode(&plaintext.0),
    })
}

pub(super) fn decrypt(
    envelope: &CredentialsEnvelope,
    key: &[u8],
) -> Result<SecretBytes, VaultError> {
    if key.len() != KEY_BYTES {
        return Err(VaultError::InvalidKey);
    }
    let (nonce_bytes, ciphertext) = envelope.nonce_and_ciphertext()?;
    let nonce =
        Nonce::try_assume_unique_for_key(&nonce_bytes).map_err(|_| VaultError::InvalidEnvelope)?;
    let unbound = UnboundKey::new(&aead::AES_256_GCM, key).map_err(|_| VaultError::InvalidKey)?;
    let key = LessSafeKey::new(unbound);
    let associated_data = associated_data(&envelope.format, envelope.key_reference());
    let mut plaintext = ciphertext;
    let plaintext_len = {
        let opened = key
            .open_in_place(nonce, Aad::from(associated_data.as_slice()), &mut plaintext)
            .map_err(|_| VaultError::AuthenticationFailed)?;
        opened.len()
    };
    plaintext.truncate(plaintext_len);
    Ok(SecretBytes::new(plaintext))
}

pub(super) fn serialize_envelope(envelope: &CredentialsEnvelope) -> Result<Vec<u8>, VaultError> {
    serde_json::to_vec(envelope).map_err(|_| VaultError::InvalidEnvelope)
}

fn associated_data(format: &str, key_reference: &str) -> Vec<u8> {
    let mut data = Vec::with_capacity(format.len() + key_reference.len() + 8);
    data.extend_from_slice(format.as_bytes());
    data.extend_from_slice(b":v1:");
    data.extend_from_slice(key_reference.as_bytes());
    data
}

pub(super) trait MasterKeyStore: Send + Sync {
    fn store(&self, key_reference: &str, key: &[u8]) -> Result<(), VaultError>;
    fn retrieve(&self, key_reference: &str) -> Result<SecretBytes, VaultError>;
    fn delete(&self, key_reference: &str) -> Result<(), VaultError>;

    fn complete_identity_migration(&self, _key_reference: &str) -> Result<(), VaultError> {
        Ok(())
    }
}

fn retrieve_with_legacy(
    current: &dyn MasterKeyStore,
    legacy: &dyn MasterKeyStore,
    key_reference: &str,
) -> Result<SecretBytes, VaultError> {
    match current.retrieve(key_reference) {
        Ok(key) => Ok(key),
        Err(VaultError::MissingKey) => {
            let key = legacy.retrieve(key_reference)?;
            current.store(key_reference, key.as_slice())?;
            Ok(key)
        }
        Err(error) => Err(error),
    }
}

fn delete_from_both(
    current: &dyn MasterKeyStore,
    legacy: &dyn MasterKeyStore,
    key_reference: &str,
) -> Result<(), VaultError> {
    let current_result = current.delete(key_reference);
    let legacy_result = legacy.delete(key_reference);
    current_result?;
    legacy_result
}

#[cfg(not(test))]
pub(super) struct NativeMasterKeyStore {
    current: ServiceMasterKeyStore,
    legacy: ServiceMasterKeyStore,
}

#[cfg(not(test))]
struct ServiceMasterKeyStore {
    service: &'static str,
}

#[cfg(not(test))]
impl MasterKeyStore for NativeMasterKeyStore {
    fn store(&self, key_reference: &str, key: &[u8]) -> Result<(), VaultError> {
        self.current.store(key_reference, key)
    }

    fn retrieve(&self, key_reference: &str) -> Result<SecretBytes, VaultError> {
        retrieve_with_legacy(&self.current, &self.legacy, key_reference)
    }

    fn delete(&self, key_reference: &str) -> Result<(), VaultError> {
        delete_from_both(&self.current, &self.legacy, key_reference)
    }

    fn complete_identity_migration(&self, key_reference: &str) -> Result<(), VaultError> {
        self.legacy.delete(key_reference)
    }
}

#[cfg(not(test))]
impl MasterKeyStore for ServiceMasterKeyStore {
    fn store(&self, key_reference: &str, key: &[u8]) -> Result<(), VaultError> {
        let entry = platform_entry(self.service, key_reference)?;
        entry.set_secret(key).map_err(|_| VaultError::Unavailable)
    }

    fn retrieve(&self, key_reference: &str) -> Result<SecretBytes, VaultError> {
        let entry = platform_entry(self.service, key_reference)?;
        match entry.get_secret() {
            Ok(key) => Ok(SecretBytes::new(key)),
            Err(keyring_core::Error::NoEntry) => Err(VaultError::MissingKey),
            Err(_) => Err(VaultError::Unavailable),
        }
    }

    fn delete(&self, key_reference: &str) -> Result<(), VaultError> {
        let entry = platform_entry(self.service, key_reference)?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
            Err(_) => Err(VaultError::Unavailable),
        }
    }
}

#[cfg(target_os = "linux")]
#[cfg(all(not(test), target_os = "linux"))]
fn platform_entry(service: &str, key_reference: &str) -> Result<keyring_core::Entry, VaultError> {
    let store: Arc<keyring_core::CredentialStore> =
        zbus_secret_service_keyring_store::Store::new().map_err(|_| VaultError::Unavailable)?;
    keyring_core::Entry::new_in_store(&store, service, key_reference)
        .map_err(|_| VaultError::Unavailable)
}

#[cfg(target_os = "macos")]
#[cfg(all(not(test), target_os = "macos"))]
fn platform_entry(service: &str, key_reference: &str) -> Result<keyring_core::Entry, VaultError> {
    let store: Arc<keyring_core::CredentialStore> =
        apple_native_keyring_store::keychain::Store::new().map_err(|_| VaultError::Unavailable)?;
    keyring_core::Entry::new_in_store(&store, service, key_reference)
        .map_err(|_| VaultError::Unavailable)
}

#[cfg(target_os = "windows")]
#[cfg(all(not(test), target_os = "windows"))]
fn platform_entry(service: &str, key_reference: &str) -> Result<keyring_core::Entry, VaultError> {
    let store: Arc<keyring_core::CredentialStore> =
        windows_native_keyring_store::Store::new().map_err(|_| VaultError::Unavailable)?;
    let modifiers = std::collections::HashMap::from([("persistence", "Local")]);
    keyring_core::Entry::new_in_store_with_modifiers(&store, service, key_reference, &modifiers)
        .map_err(|_| VaultError::Unavailable)
}

#[cfg(all(
    not(test),
    not(any(target_os = "linux", target_os = "macos", target_os = "windows"))
))]
fn platform_entry(_service: &str, _key_reference: &str) -> Result<keyring_core::Entry, VaultError> {
    Err(VaultError::Unavailable)
}

#[cfg(not(test))]
pub(super) fn default_master_key_store() -> Box<dyn MasterKeyStore> {
    Box::new(NativeMasterKeyStore {
        current: ServiceMasterKeyStore {
            service: KEYRING_SERVICE,
        },
        legacy: ServiceMasterKeyStore {
            service: LEGACY_KEYRING_SERVICE,
        },
    })
}

#[cfg(test)]
pub(super) fn default_master_key_store() -> Box<dyn MasterKeyStore> {
    Box::new(TestMasterKeyStore { service: "current" })
}

#[cfg(test)]
#[derive(Clone, Copy)]
struct TestMasterKeyStore {
    service: &'static str,
}

#[cfg(test)]
type TestMasterKeyMap = std::collections::HashMap<(String, String), Vec<u8>>;

#[cfg(test)]
static TEST_MASTER_KEYS: std::sync::OnceLock<std::sync::Mutex<TestMasterKeyMap>> =
    std::sync::OnceLock::new();

#[cfg(test)]
impl MasterKeyStore for TestMasterKeyStore {
    fn store(&self, key_reference: &str, key: &[u8]) -> Result<(), VaultError> {
        let keys = TEST_MASTER_KEYS.get_or_init(Default::default);
        keys.lock().map_err(|_| VaultError::Unavailable)?.insert(
            (self.service.to_owned(), key_reference.to_owned()),
            key.to_vec(),
        );
        Ok(())
    }

    fn retrieve(&self, key_reference: &str) -> Result<SecretBytes, VaultError> {
        let keys = TEST_MASTER_KEYS.get_or_init(Default::default);
        keys.lock()
            .map_err(|_| VaultError::Unavailable)?
            .get(&(self.service.to_owned(), key_reference.to_owned()))
            .cloned()
            .map(SecretBytes::new)
            .ok_or(VaultError::MissingKey)
    }

    fn delete(&self, key_reference: &str) -> Result<(), VaultError> {
        let keys = TEST_MASTER_KEYS.get_or_init(Default::default);
        if let Some(mut key) = keys
            .lock()
            .map_err(|_| VaultError::Unavailable)?
            .remove(&(self.service.to_owned(), key_reference.to_owned()))
        {
            key.zeroize();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_key_is_copied_before_its_namespace_is_cleaned() {
        let current = TestMasterKeyStore { service: "current" };
        let legacy = TestMasterKeyStore { service: "legacy" };
        let reference = uuid::Uuid::new_v4().to_string();
        let expected = vec![37; KEY_BYTES];
        legacy.store(&reference, &expected).unwrap();

        let migrated = retrieve_with_legacy(&current, &legacy, &reference).unwrap();
        assert_eq!(migrated.as_slice(), expected);
        assert_eq!(current.retrieve(&reference).unwrap().as_slice(), expected);
        assert_eq!(legacy.retrieve(&reference).unwrap().as_slice(), expected);

        legacy.delete(&reference).unwrap();
        assert_eq!(current.retrieve(&reference).unwrap().as_slice(), expected);
        current.delete(&reference).unwrap();
    }

    #[test]
    fn credential_key_deletion_cleans_both_namespaces() {
        let current = TestMasterKeyStore { service: "current" };
        let legacy = TestMasterKeyStore { service: "legacy" };
        let reference = uuid::Uuid::new_v4().to_string();
        current.store(&reference, &[1; KEY_BYTES]).unwrap();
        legacy.store(&reference, &[2; KEY_BYTES]).unwrap();

        delete_from_both(&current, &legacy, &reference).unwrap();
        assert!(matches!(
            current.retrieve(&reference),
            Err(VaultError::MissingKey)
        ));
        assert!(matches!(
            legacy.retrieve(&reference),
            Err(VaultError::MissingKey)
        ));
    }
}
