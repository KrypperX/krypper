//! Per-user persistence for explicit provider probes and runtime capability evidence.

use super::settings::{
    ensure_private_permissions_with_source, open_private_file, persist_private_file,
    PrivateFileWriteError, PrivatePermissionsError, UserSettingsPaths,
};
use crate::brain::capability_evidence::{
    configuration_revision, new_configuration_revision_key, now_unix_secs, CapabilityFreshness,
    ProviderEvidenceRecord, ProviderEvidenceStore,
};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::{fmt, fs};

const MAX_EVIDENCE_BYTES: u64 = 512 * 1024;
const REVISION_KEY_BYTES: usize = 64;

#[derive(Debug)]
pub(super) enum ModelEvidenceError {
    FileIo(&'static str, PathBuf, io::Error),
    NotRegularFile(PathBuf),
    Permissions(PrivatePermissionsError),
    TooLarge,
    InvalidDocument,
    InvalidRecord,
    Encode,
    Write(PrivateFileWriteError),
    InvalidKey,
    KeyPermissions(PrivatePermissionsError),
    KeyIo(io::Error),
    CreateKey(PrivateFileWriteError),
}

impl fmt::Display for ModelEvidenceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FileIo(action, path, source) => write!(
                formatter,
                "cannot {action} provider evidence '{}': {}",
                path.display(),
                source.kind()
            ),
            Self::NotRegularFile(path) => write!(
                formatter,
                "provider evidence '{}' is not a regular file",
                path.display()
            ),
            Self::Permissions(source) => fmt::Display::fmt(source, formatter),
            Self::TooLarge => formatter.write_str("provider evidence exceeds its storage limit"),
            Self::InvalidDocument => formatter
                .write_str("provider evidence is invalid JSON or has an unsupported version"),
            Self::InvalidRecord => formatter.write_str("provider evidence is invalid"),
            Self::Encode => formatter.write_str("cannot serialize provider evidence"),
            Self::Write(source) => fmt::Display::fmt(source, formatter),
            Self::InvalidKey | Self::KeyPermissions(_) => formatter.write_str(
                "provider evidence key is invalid; reset per-user settings to replace it",
            ),
            Self::KeyIo(_) => formatter.write_str("cannot read the private provider evidence key"),
            Self::CreateKey(_) => {
                formatter.write_str("cannot create the private provider evidence key")
            }
        }
    }
}

impl std::error::Error for ModelEvidenceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::FileIo(_, _, source) | Self::KeyIo(source) => Some(source),
            Self::Permissions(source) | Self::KeyPermissions(source) => Some(source),
            Self::Write(source) | Self::CreateKey(source) => Some(source),
            _ => None,
        }
    }
}

pub(super) fn configuration_revision_for_probe(
    paths: &UserSettingsPaths,
    provider: &str,
    model: &str,
    config_values: &[(&str, &str)],
) -> Result<String, ModelEvidenceError> {
    let key = load_or_create_revision_key(&paths.model_evidence_key)?;
    Ok(configuration_revision(&key, provider, model, config_values))
}

pub(super) fn existing_configuration_revision_for_probe(
    path: &Path,
    provider: &str,
    model: &str,
    config_values: &[(&str, &str)],
) -> Result<Option<String>, ModelEvidenceError> {
    Ok(read_revision_key(path)?
        .map(|key| configuration_revision(&key, provider, model, config_values)))
}

pub(super) fn record_probe(
    path: &Path,
    record: ProviderEvidenceRecord,
) -> Result<CapabilityFreshness, ModelEvidenceError> {
    let mut store = load(path)?;
    let provider = record.provider.clone();
    let model = record.model.clone();
    let revision = record.configuration_revision.clone();
    store
        .record(record)
        .map_err(|_| ModelEvidenceError::InvalidRecord)?;
    let bytes = serde_json::to_vec_pretty(&store).map_err(|_| ModelEvidenceError::Encode)?;
    if bytes.len() as u64 > MAX_EVIDENCE_BYTES {
        return Err(ModelEvidenceError::TooLarge);
    }
    persist_private_file(path, &bytes, "provider evidence").map_err(ModelEvidenceError::Write)?;
    Ok(store.freshness(&provider, &model, &revision, now_unix_secs()))
}

pub(super) fn records(path: &Path) -> Result<Vec<ProviderEvidenceRecord>, ModelEvidenceError> {
    Ok(load(path)?.records().to_vec())
}

fn load(path: &Path) -> Result<ProviderEvidenceStore, ModelEvidenceError> {
    let inspect_error = |cause| ModelEvidenceError::FileIo("inspect", path.to_owned(), cause);
    let read_error = |cause| ModelEvidenceError::FileIo("read", path.to_owned(), cause);
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(cause) if cause.kind() == io::ErrorKind::NotFound => {
            return Ok(ProviderEvidenceStore::new())
        }
        Err(cause) => return Err(inspect_error(cause)),
    };
    if !metadata.file_type().is_file() {
        return Err(ModelEvidenceError::NotRegularFile(path.to_owned()));
    }
    let file = open_private_file(path).map_err(read_error)?;
    let opened_metadata = file.metadata().map_err(inspect_error)?;
    if !opened_metadata.is_file() {
        return Err(ModelEvidenceError::NotRegularFile(path.to_owned()));
    }
    ensure_private_permissions_with_source(path, &opened_metadata, "provider evidence")
        .map_err(ModelEvidenceError::Permissions)?;
    let mut bytes = Vec::new();
    file.take(MAX_EVIDENCE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(read_error)?;
    if bytes.len() as u64 > MAX_EVIDENCE_BYTES {
        return Err(ModelEvidenceError::TooLarge);
    }
    ProviderEvidenceStore::from_json(&bytes).map_err(|_| ModelEvidenceError::InvalidDocument)
}

fn load_or_create_revision_key(path: &Path) -> Result<[u8; 32], ModelEvidenceError> {
    if let Some(key) = read_revision_key(path)? {
        return Ok(key);
    }
    let key = new_configuration_revision_key();
    let encoded = encode_hex(&key);
    match persist_private_file(path, encoded.as_bytes(), "provider evidence key") {
        Ok(()) => Ok(key),
        // A concurrent process may have created the file after our read.
        Err(write_error) => match read_revision_key(path) {
            Ok(Some(key)) => Ok(key),
            _ => Err(ModelEvidenceError::CreateKey(write_error)),
        },
    }
}

fn read_revision_key(path: &Path) -> Result<Option<[u8; 32]>, ModelEvidenceError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(cause) if cause.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(cause) => return Err(ModelEvidenceError::KeyIo(cause)),
    };
    if !metadata.file_type().is_file() {
        return Err(ModelEvidenceError::InvalidKey);
    }
    let file = open_private_file(path).map_err(ModelEvidenceError::KeyIo)?;
    let opened_metadata = file.metadata().map_err(ModelEvidenceError::KeyIo)?;
    if !opened_metadata.is_file() {
        return Err(ModelEvidenceError::InvalidKey);
    }
    ensure_private_permissions_with_source(path, &opened_metadata, "provider evidence key")
        .map_err(ModelEvidenceError::KeyPermissions)?;
    let mut bytes = Vec::new();
    file.take((REVISION_KEY_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(ModelEvidenceError::KeyIo)?;
    if bytes.len() != REVISION_KEY_BYTES {
        return Err(ModelEvidenceError::InvalidKey);
    }
    decode_hex(&bytes)
        .map(Some)
        .ok_or(ModelEvidenceError::InvalidKey)
}

fn encode_hex(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn decode_hex(bytes: &[u8]) -> Option<[u8; 32]> {
    let mut decoded = [0_u8; 32];
    let (pairs, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return None;
    }
    for (index, pair) in pairs.iter().enumerate() {
        let high = hex_value(pair[0])?;
        let low = hex_value(pair[1])?;
        decoded[index] = (high << 4) | low;
    }
    Some(decoded)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brain::capability_evidence::{EvidenceHealth, ProviderEvidenceObservation};
    use crate::brain::ModelTokenUsage;
    use crate::test_support::TempDir;

    fn paths(directory: &TempDir) -> UserSettingsPaths {
        UserSettingsPaths {
            model: directory.path().join("config.toml"),
            credentials: directory.path().join("credentials.json"),
            permission_mode: directory.path().join("permission-mode"),
            provider_profiles: directory.path().join("provider-profiles.json"),
            model_evidence: directory.path().join("model-evidence.json"),
            model_evidence_key: directory.path().join("model-evidence.key"),
            offline_process: directory.path().join("offline-process.json"),
        }
    }

    #[test]
    fn malformed_evidence_and_keys_do_not_expose_their_contents() {
        use std::error::Error;

        let directory = TempDir::new();
        let paths = paths(&directory);
        let evidence = &paths.model_evidence;
        let key = &paths.model_evidence_key;
        assert!(records(evidence).unwrap().is_empty());
        assert!(read_revision_key(key).unwrap().is_none());

        persist_private_file(evidence, b"private-marker", "provider evidence").unwrap();
        let error = records(evidence).unwrap_err();
        assert!(matches!(error, ModelEvidenceError::InvalidDocument));
        assert!(!format!("{error:?} {error}").contains("private-marker"));
        assert!(error.source().is_none());

        persist_private_file(key, b"private-marker", "provider evidence key").unwrap();
        let error = read_revision_key(key).unwrap_err();
        assert!(matches!(error, ModelEvidenceError::InvalidKey));
        assert!(!format!("{error:?} {error}").contains("private-marker"));
        assert!(error.source().is_none());

        persist_private_file(
            evidence,
            &vec![0; MAX_EVIDENCE_BYTES as usize + 1],
            "provider evidence",
        )
        .unwrap();
        assert!(matches!(
            records(evidence),
            Err(ModelEvidenceError::TooLarge)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn evidence_and_key_inspection_retain_io_causes() {
        use std::error::Error;

        let directory = TempDir::new();
        let file = directory.path().join("file");
        fs::write(&file, b"").unwrap();
        let child = file.join("child");
        let evidence = records(&child).unwrap_err();
        let key = read_revision_key(&child).unwrap_err();
        assert!(matches!(
            evidence,
            ModelEvidenceError::FileIo("inspect", _, _)
        ));
        assert!(matches!(key, ModelEvidenceError::KeyIo(_)));
        for error in [evidence, key] {
            assert!(error.source().unwrap().is::<io::Error>());
        }
    }

    #[test]
    fn configuration_revision_key_is_private_stable_and_secret_free() {
        let directory = TempDir::new();
        let paths = paths(&directory);
        let config = [("account", "account-1"), ("token", "test-secret-value")];
        let first =
            configuration_revision_for_probe(&paths, "cloudflare", "@cf/model", &config).unwrap();
        let second =
            configuration_revision_for_probe(&paths, "cloudflare", "@cf/model", &config).unwrap();
        assert_eq!(first, second);
        assert!(!first.contains("test-secret-value"));
        assert!(!fs::read_to_string(paths.model_evidence_key)
            .unwrap()
            .contains("test-secret-value"));
    }

    #[test]
    fn evidence_file_round_trips_only_the_allowlisted_record_fields() {
        let directory = TempDir::new();
        let paths = paths(&directory);
        let revision = configuration_revision_for_probe(
            &paths,
            "cloudflare",
            "@cf/model",
            &[("token", "test-secret-value")],
        )
        .unwrap();
        let record = ProviderEvidenceRecord::new(
            "cloudflare",
            "@cf/model",
            &revision,
            ProviderEvidenceObservation {
                observed_at_unix_secs: 100,
                health: EvidenceHealth::Healthy,
                latency_ms: 19,
                rate_limit_status: None,
                retry_after_secs: None,
                failure_code: None,
                usage: Some(ModelTokenUsage {
                    prompt_tokens: Some(2),
                    completion_tokens: Some(3),
                    total_tokens: Some(5),
                    cached_prompt_tokens: None,
                    reasoning_completion_tokens: None,
                }),
            },
        )
        .unwrap();
        record_probe(&paths.model_evidence, record).unwrap();
        let bytes = fs::read(&paths.model_evidence).unwrap();
        let text = std::str::from_utf8(&bytes).unwrap();
        assert!(!text.contains("test-secret-value"));
        assert!(!text.contains("prompt text"));
        assert!(!text.contains("response text"));
        let loaded = load(&paths.model_evidence).unwrap();
        assert_eq!(loaded.records().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn evidence_and_revision_key_have_private_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let directory = TempDir::new();
        let paths = paths(&directory);
        let revision =
            configuration_revision_for_probe(&paths, "openai", "model-x", &[("api-key", "secret")])
                .unwrap();
        let record = ProviderEvidenceRecord::new(
            "openai",
            "model-x",
            &revision,
            ProviderEvidenceObservation {
                observed_at_unix_secs: 1,
                health: EvidenceHealth::Unhealthy,
                latency_ms: 4,
                rate_limit_status: Some(429),
                retry_after_secs: Some(3),
                failure_code: None,
                usage: None,
            },
        )
        .unwrap();
        record_probe(&paths.model_evidence, record).unwrap();
        assert_eq!(
            fs::metadata(&paths.model_evidence_key)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&paths.model_evidence)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        let settings_root = paths.model_evidence.parent().unwrap();
        fs::set_permissions(settings_root, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(
            records(&paths.model_evidence),
            Err(ModelEvidenceError::Permissions(_))
        ));
        assert!(matches!(
            read_revision_key(&paths.model_evidence_key),
            Err(ModelEvidenceError::KeyPermissions(_))
        ));
    }

    #[test]
    fn reset_removes_local_evidence_and_its_revision_key() {
        let directory = TempDir::new();
        let paths = paths(&directory);
        configuration_revision_for_probe(&paths, "openai", "model-x", &[]).unwrap();
        fs::write(&paths.model, "provider = \"openai\"\nmodel = \"model-x\"\n").unwrap();
        fs::write(&paths.model_evidence, b"placeholder evidence").unwrap();

        super::super::settings::remove_settings(&paths).unwrap();

        assert!(!paths.model_evidence.exists());
        assert!(!paths.model_evidence_key.exists());
        assert!(!paths.model.exists());
    }
}
