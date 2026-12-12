//! Credential transaction journal encoding and interrupted-write recovery.

use super::super::credential_vault::{self, CredentialsEnvelope, MasterKeyStore};
use super::{
    inspect_existing_document, map_vault_error, migrate_legacy_provider_credential_names,
    open_private_file, read_private_bytes, remove_file_if_present, validate_credential_values,
    zeroize_values, CredentialFileWriter, CredentialStoreError, MAX_CREDENTIAL_PLAINTEXT_BYTES,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use zeroize::Zeroize;

pub(super) const CREDENTIAL_TRANSACTION_VERSION: u8 = 1;
const CREDENTIAL_TRANSACTION_FILE: &str = "credentials.json.pending";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CredentialTransaction {
    pub(super) version: u8,
    pub(super) old_key_reference: Option<String>,
    pub(super) new_key_reference: Option<String>,
}

pub(super) enum ExistingCredentialDocument {
    Missing,
    Legacy(BTreeMap<String, String>),
    Encrypted(CredentialsEnvelope),
}

pub(super) fn credential_journal_path(path: &Path) -> PathBuf {
    path.with_file_name(CREDENTIAL_TRANSACTION_FILE)
}

pub(super) fn write_credential_journal(
    path: &Path,
    journal: &CredentialTransaction,
    writer: &dyn CredentialFileWriter,
) -> Result<(), CredentialStoreError> {
    let bytes = serde_json::to_vec(journal)
        .map_err(|_| CredentialStoreError::TransactionInterrupted(path.to_owned()))?;
    writer
        .write_journal(&credential_journal_path(path), &bytes)
        .map_err(|cause| CredentialStoreError::JournalWrite(path.to_owned(), cause))
}

fn read_credential_journal(
    path: &Path,
) -> Result<Option<CredentialTransaction>, CredentialStoreError> {
    let journal_path = credential_journal_path(path);
    let Some(mut bytes) = read_private_bytes(&journal_path, 4096, open_private_file)? else {
        return Ok(None);
    };
    let parsed = serde_json::from_slice::<CredentialTransaction>(&bytes)
        .map_err(|_| CredentialStoreError::TransactionInterrupted(path.to_owned()));
    bytes.zeroize();
    let journal = parsed?;
    if journal.version != CREDENTIAL_TRANSACTION_VERSION
        || journal
            .old_key_reference
            .as_deref()
            .is_some_and(|reference| !valid_key_reference(reference))
        || journal
            .new_key_reference
            .as_deref()
            .is_some_and(|reference| !valid_key_reference(reference))
    {
        return Err(CredentialStoreError::TransactionInterrupted(
            path.to_owned(),
        ));
    }
    Ok(Some(journal))
}

fn valid_key_reference(reference: &str) -> bool {
    uuid::Uuid::parse_str(reference).is_ok_and(|parsed| parsed.to_string() == reference)
}

pub(super) fn recover_credential_transaction(
    path: &Path,
    key_store: &dyn MasterKeyStore,
    open_file: impl FnOnce(&Path) -> io::Result<File>,
    _writer: &dyn CredentialFileWriter,
) -> Result<(), CredentialStoreError> {
    let Some(journal) = read_credential_journal(path)? else {
        return Ok(());
    };
    let mut existing = inspect_existing_document(path, open_file)?;
    let active_reference = match &existing {
        ExistingCredentialDocument::Encrypted(envelope) => {
            Some(envelope.key_reference().to_owned())
        }
        ExistingCredentialDocument::Missing | ExistingCredentialDocument::Legacy(_) => None,
    };
    verify_existing_document(path, &mut existing, key_store)?;
    match journal.new_key_reference.as_deref() {
        Some(new_reference) if active_reference.as_deref() == Some(new_reference) => {
            if let Some(old_reference) = journal.old_key_reference.as_deref() {
                if old_reference != new_reference {
                    delete_master_key(path, key_store, old_reference)?;
                }
            }
        }
        Some(new_reference)
            if active_reference == journal.old_key_reference
                && (active_reference.is_some()
                    || matches!(
                        existing,
                        ExistingCredentialDocument::Missing | ExistingCredentialDocument::Legacy(_)
                    )) =>
        {
            delete_master_key(path, key_store, new_reference)?;
        }
        None if active_reference == journal.old_key_reference => {
            // The file removal did not commit; keep the referenced key.
        }
        None if active_reference.is_none()
            && matches!(existing, ExistingCredentialDocument::Missing) =>
        {
            if let Some(old_reference) = journal.old_key_reference.as_deref() {
                delete_master_key(path, key_store, old_reference)?;
            }
        }
        _ => {
            return Err(CredentialStoreError::TransactionInterrupted(
                path.to_owned(),
            ));
        }
    }
    remove_file_if_present(
        &credential_journal_path(path),
        "credential transaction journal",
    )
    .map_err(|_| CredentialStoreError::TransactionInterrupted(path.to_owned()))
}

pub(super) fn verify_existing_document(
    path: &Path,
    document: &mut ExistingCredentialDocument,
    key_store: &dyn MasterKeyStore,
) -> Result<(), CredentialStoreError> {
    match document {
        ExistingCredentialDocument::Missing => Ok(()),
        ExistingCredentialDocument::Legacy(values) => {
            let result = validate_credential_values(path, values);
            zeroize_values(values);
            result
        }
        ExistingCredentialDocument::Encrypted(envelope) => {
            let key = key_store
                .retrieve(envelope.key_reference())
                .map_err(|cause| map_vault_error(path, cause))?;
            let plaintext = credential_vault::decrypt(envelope, key.as_slice())
                .map_err(|cause| map_vault_error(path, cause))?;
            let mut values: BTreeMap<String, String> = serde_json::from_slice(plaintext.as_slice())
                .map_err(|_| CredentialStoreError::InvalidValue(path.to_owned()))?;
            let result = if plaintext.as_slice().len() > MAX_CREDENTIAL_PLAINTEXT_BYTES
                || migrate_legacy_provider_credential_names(&mut values).is_err()
            {
                Err(CredentialStoreError::InvalidValue(path.to_owned()))
            } else {
                validate_credential_values(path, &values)
            };
            zeroize_values(&mut values);
            result
        }
    }
}

fn delete_master_key(
    path: &Path,
    key_store: &dyn MasterKeyStore,
    key_reference: &str,
) -> Result<(), CredentialStoreError> {
    key_store
        .delete(key_reference)
        .map_err(|cause| map_vault_error(path, cause))
}

pub(super) fn remove_credentials_unlocked(
    path: &Path,
    old_key_reference: Option<String>,
    key_store: &dyn MasterKeyStore,
    writer: &dyn CredentialFileWriter,
) -> Result<(), CredentialStoreError> {
    let Some(old_key_reference) = old_key_reference else {
        remove_file_if_present(path, "credential store")
            .map_err(|_| CredentialStoreError::TransactionInterrupted(path.to_owned()))?;
        return Ok(());
    };
    let journal = CredentialTransaction {
        version: CREDENTIAL_TRANSACTION_VERSION,
        old_key_reference: Some(old_key_reference),
        new_key_reference: None,
    };
    write_credential_journal(path, &journal, writer)?;
    if remove_file_if_present(path, "credential store").is_err() {
        recover_credential_transaction(path, key_store, open_private_file, writer)?;
        return Err(CredentialStoreError::TransactionInterrupted(
            path.to_owned(),
        ));
    }
    recover_credential_transaction(path, key_store, open_private_file, writer)
        .map_err(|_| CredentialStoreError::TransactionInterrupted(path.to_owned()))
}
