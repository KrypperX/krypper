use super::permission_mode::{PermissionModeSettingsError, MAX_PERMISSION_MODE_BYTES};
use super::*;
use crate::test_support::TempDir;
use crate::tools::permission_policy::PermissionMode;
use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

#[derive(Default)]
struct TestKeyStore {
    keys: Mutex<HashMap<String, Vec<u8>>>,
    locked: bool,
}

impl TestKeyStore {
    fn key_count(&self) -> usize {
        self.keys.lock().unwrap().len()
    }
}

impl MasterKeyStore for TestKeyStore {
    fn store(&self, key_reference: &str, key: &[u8]) -> Result<(), VaultError> {
        if self.locked {
            return Err(VaultError::Unavailable);
        }
        self.keys
            .lock()
            .map_err(|_| VaultError::Unavailable)?
            .insert(key_reference.to_owned(), key.to_vec());
        Ok(())
    }

    fn retrieve(&self, key_reference: &str) -> Result<SecretBytes, VaultError> {
        if self.locked {
            return Err(VaultError::Unavailable);
        }
        self.keys
            .lock()
            .map_err(|_| VaultError::Unavailable)?
            .get(key_reference)
            .cloned()
            .map(SecretBytes::new)
            .ok_or(VaultError::MissingKey)
    }

    fn delete(&self, key_reference: &str) -> Result<(), VaultError> {
        if self.locked {
            return Err(VaultError::Unavailable);
        }
        if let Some(mut key) = self
            .keys
            .lock()
            .map_err(|_| VaultError::Unavailable)?
            .remove(key_reference)
        {
            key.zeroize();
        }
        Ok(())
    }
}

impl Drop for TestKeyStore {
    fn drop(&mut self) {
        if let Ok(keys) = self.keys.get_mut() {
            for key in keys.values_mut() {
                key.zeroize();
            }
        }
    }
}

struct FailBeforeCredentialReplace;

impl CredentialFileWriter for FailBeforeCredentialReplace {
    fn write_journal(&self, path: &Path, bytes: &[u8]) -> Result<(), PrivateFileWriteError> {
        PrivateCredentialFileWriter.write_journal(path, bytes)
    }

    fn write_document(&self, _path: &Path, _bytes: &[u8]) -> Result<(), PrivateFileWriteError> {
        Err(PrivateFileWriteError::before(
            "simulated interruption before replacement",
        ))
    }
}

struct CommitThenReportSyncFailure;

impl CredentialFileWriter for CommitThenReportSyncFailure {
    fn write_journal(&self, path: &Path, bytes: &[u8]) -> Result<(), PrivateFileWriteError> {
        PrivateCredentialFileWriter.write_journal(path, bytes)
    }

    fn write_document(&self, path: &Path, bytes: &[u8]) -> Result<(), PrivateFileWriteError> {
        persist_private_file(path, bytes, "credential store")?;
        Err(PrivateFileWriteError::AfterCommit {
            message: "simulated directory sync failure".to_owned(),
            source: None,
        })
    }
}

fn credentials_with_secret(secret: &str) -> CredentialStore {
    let mut credentials = CredentialStore::empty();
    credentials.insert("OPENAI_API_KEY", secret.to_owned());
    credentials
}

fn credential_error<T>(result: Result<T, CredentialStoreError>) -> CredentialStoreError {
    match result {
        Err(error) => error,
        Ok(_) => panic!("credential operation unexpectedly succeeded"),
    }
}

#[test]
fn model_configuration_write_errors_preserve_safe_diagnostics() {
    use std::error::Error;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("model.toml");
    let invalid = save_model_defaults(&path, "openai", "private-marker\n").unwrap_err();
    assert!(matches!(
        invalid,
        ModelConfigurationWriteError::InvalidModel
    ));
    assert_eq!(invalid.to_string(), "invalid model ID");
    assert!(!format!("{invalid:?}").contains("private-marker"));
    assert!(invalid.source().is_none());

    let budget = save_model_configuration(
        &path,
        "openai",
        "gpt-4.1",
        RoutingMode::Automatic,
        false,
        Some(0),
    )
    .unwrap_err();
    assert!(matches!(
        budget,
        ModelConfigurationWriteError::FallbackBudget
    ));
    assert_eq!(
        budget.to_string(),
        format!("fallback budget must be between 1 and {MAX_FALLBACK_BUDGET_MICRO_USD} micro-USD")
    );
    assert!(!path.exists());

    let routing = save_model_configuration(
        &path,
        "openai",
        "gpt-4.1",
        RoutingMode::Manual,
        true,
        Some(0),
    )
    .unwrap_err();
    assert!(matches!(routing, ModelConfigurationWriteError::Routing(_)));
    assert_eq!(
        routing.to_string(),
        "cross-provider routing and fallback require automatic routing"
    );

    let encode = ModelConfigurationWriteError::Encode;
    assert_eq!(encode.to_string(), "cannot serialize model configuration");
    assert_eq!(format!("{encode:?}"), "Encode");
    assert!(encode.source().is_none());

    fs::create_dir(&path).unwrap();
    let write = save_model_defaults(&path, "openai", "gpt-4.1").unwrap_err();
    assert!(matches!(
        write,
        ModelConfigurationWriteError::Write(PrivateFileWriteError::BeforeCommit { .. })
    ));
    assert!(write.source().unwrap().is::<PrivateFileWriteError>());
    assert!(path.is_dir());
}

#[test]
fn remove_settings_preserves_bulk_state_error_text_and_partial_progress() {
    let empty_directory = TempDir::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(empty_directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
    }
    let empty_paths = UserSettingsPaths {
        model: empty_directory.path().join("config.toml"),
        credentials: empty_directory.path().join("credentials.json"),
        permission_mode: empty_directory.path().join(PERMISSION_MODE_FILE),
        provider_profiles: empty_directory.path().join(PROVIDER_PROFILES_FILE),
        model_evidence: empty_directory.path().join(MODEL_EVIDENCE_FILE),
        model_evidence_key: empty_directory.path().join(MODEL_EVIDENCE_KEY_FILE),
        offline_process: empty_directory.path().join(OFFLINE_PROCESS_FILE),
    };
    remove_settings(&empty_paths).unwrap();

    let directory = TempDir::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
    }
    let paths = UserSettingsPaths {
        model: directory.path().join("config.toml"),
        credentials: directory.path().join("credentials.json"),
        permission_mode: directory.path().join(PERMISSION_MODE_FILE),
        provider_profiles: directory.path().join(PROVIDER_PROFILES_FILE),
        model_evidence: directory.path().join(MODEL_EVIDENCE_FILE),
        model_evidence_key: directory.path().join(MODEL_EVIDENCE_KEY_FILE),
        offline_process: directory.path().join(OFFLINE_PROCESS_FILE),
    };
    fs::write(&paths.model, b"provider = 'ollama'\n").unwrap();
    fs::write(&paths.provider_profiles, b"profiles").unwrap();
    let blocked_state = paths.model.with_file_name("task-routing-blocked.json");
    fs::create_dir(&blocked_state).unwrap();
    let expected_kind = fs::remove_file(&blocked_state).unwrap_err().kind();

    let error = remove_settings(&paths).unwrap_err();
    assert!(matches!(error, SettingsResetError::RoutingState(_)));
    assert_eq!(
        error.to_string(),
        format!(
            "cannot remove task routing state '{}': {expected_kind}",
            blocked_state.display()
        )
    );
    assert!(!paths.provider_profiles.exists());
    assert!(paths.model.exists());
    assert!(blocked_state.is_dir());
    fs::create_dir(&paths.provider_profiles).unwrap();
    let error = remove_settings(&paths).unwrap_err();
    let SettingsResetError::File(cause) = error else {
        panic!("expected provider profile removal failure");
    };
    assert_eq!(cause.path, paths.provider_profiles);
    assert!(std::error::Error::source(&cause).unwrap().is::<io::Error>());
    assert!(paths.model.exists());
}

#[test]
fn permission_mode_is_per_user_and_defaults_to_ask() {
    let directory = TempDir::new();
    let path = directory.path().join("rejentt").join(PERMISSION_MODE_FILE);

    assert_eq!(load_permission_mode(&path).unwrap(), PermissionMode::Ask);
    save_permission_mode(&path, PermissionMode::RiskBased).unwrap();
    assert_eq!(
        load_permission_mode(&path).unwrap(),
        PermissionMode::RiskBased
    );

    save_permission_mode(&path, PermissionMode::FullAccess).unwrap();
    assert_eq!(
        load_permission_mode(&path).unwrap(),
        PermissionMode::FullAccess
    );
}

#[test]
fn permission_mode_settings_accept_a_valid_file_at_the_size_limit() {
    let directory = TempDir::new();
    let path = directory.path().join("rejentt").join(PERMISSION_MODE_FILE);
    let mut contents = b"risk-based".to_vec();
    contents.resize(MAX_PERMISSION_MODE_BYTES as usize, b' ');
    write_private_file(&path, &contents, "permission settings").unwrap();

    assert_eq!(
        load_permission_mode(&path).unwrap(),
        PermissionMode::RiskBased
    );
}

#[test]
fn permission_mode_settings_reject_oversized_files() {
    let directory = TempDir::new();
    let path = directory.path().join("rejentt").join(PERMISSION_MODE_FILE);
    save_permission_mode(&path, PermissionMode::Ask).unwrap();

    let oversized = vec![b'a'; MAX_PERMISSION_MODE_BYTES as usize + 1];
    write_private_file(&path, &oversized, "permission settings").unwrap();
    let error = load_permission_mode(&path).unwrap_err();
    assert!(matches!(
        &error,
        PermissionModeSettingsError::TooLarge(error_path) if error_path == &path
    ));
    assert_eq!(
        error.to_string(),
        format!(
            "permission settings '{}' are larger than {MAX_PERMISSION_MODE_BYTES} bytes",
            path.display()
        )
    );
}

#[test]
fn permission_mode_settings_reject_invalid_utf8() {
    let directory = TempDir::new();
    let path = directory.path().join("rejentt").join(PERMISSION_MODE_FILE);
    write_private_file(&path, &[0xff], "permission settings").unwrap();

    let error = load_permission_mode(&path).unwrap_err();
    assert!(matches!(
        &error,
        PermissionModeSettingsError::InvalidUtf8(error_path) if error_path == &path
    ));
    assert_eq!(
        error.to_string(),
        format!(
            "permission settings '{}' are not valid UTF-8",
            path.display()
        )
    );
}

#[test]
fn permission_mode_settings_reject_unknown_values() {
    let directory = TempDir::new();
    let path = directory.path().join("rejentt").join(PERMISSION_MODE_FILE);
    write_private_file(&path, b"unknown-mode\n", "permission settings").unwrap();
    let expected_reason = PermissionMode::parse("unknown-mode").unwrap_err();

    let error = load_permission_mode(&path).unwrap_err();
    assert!(matches!(
        &error,
        PermissionModeSettingsError::InvalidValue {
            path: error_path,
            reason,
        }
            if error_path == &path && *reason == expected_reason
    ));
    assert_eq!(
        error.to_string(),
        format!(
            "invalid permission settings '{}': {expected_reason}",
            path.display()
        )
    );
}

#[cfg(unix)]
#[test]
fn permission_mode_settings_reject_insecure_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let directory = TempDir::new();
    let path = directory.path().join("rejentt").join(PERMISSION_MODE_FILE);
    save_permission_mode(&path, PermissionMode::Ask).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

    let error = load_permission_mode(&path).unwrap_err();
    assert!(matches!(
        &error,
        PermissionModeSettingsError::Permissions(PrivatePermissionsError::Message(message))
            if message.contains("accessible by other users")
    ));
    assert!(error
        .to_string()
        .contains("accessible by other users; restrict its permissions"));
}

#[test]
fn permission_mode_save_errors_have_a_write_category() {
    let directory = TempDir::new();
    let regular_file = directory.path().join("not-a-directory");
    fs::write(&regular_file, b"file").unwrap();
    let path = regular_file.join(PERMISSION_MODE_FILE);

    let error = save_permission_mode(&path, PermissionMode::RiskBased).unwrap_err();
    assert!(matches!(
        &error,
        PermissionModeSettingsError::Write(PrivateFileWriteError::BeforeCommit { .. })
    ));
    assert!(
        std::error::Error::source(std::error::Error::source(&error).unwrap())
            .unwrap()
            .downcast_ref::<io::Error>()
            .is_some()
    );
    assert!(!error.to_string().is_empty());
}

#[cfg(unix)]
#[test]
fn permission_mode_settings_reject_symlinks() {
    use std::os::unix::fs::symlink;

    let directory = TempDir::new();
    let settings_directory = directory.path().join("rejentt");
    fs::create_dir_all(&settings_directory).unwrap();
    let path = settings_directory.join(PERMISSION_MODE_FILE);
    let target = directory.path().join("target");
    fs::write(&target, b"risk-based\n").unwrap();
    symlink(&target, &path).unwrap();

    let error = load_permission_mode(&path).unwrap_err();
    assert!(matches!(
        &error,
        PermissionModeSettingsError::NotRegularFile(error_path) if error_path == &path
    ));
    assert_eq!(
        error.to_string(),
        format!(
            "permission settings '{}' are not a regular file",
            path.display()
        )
    );
}

#[cfg(unix)]
#[test]
fn offline_process_settings_errors_preserve_diagnostics_without_document_contents() {
    use std::error::Error;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(OFFLINE_PROCESS_FILE);
    assert!(load_offline_process_configuration(&path).unwrap().is_none());

    fs::create_dir(&path).unwrap();
    let error = load_offline_process_configuration(&path).err().unwrap();
    assert!(matches!(
        error,
        OfflineProcessSettingsError::NotRegularFile(_)
    ));
    assert_eq!(
        error.to_string(),
        format!(
            "offline process settings '{}' are not a regular file",
            path.display()
        )
    );
    fs::remove_dir(&path).unwrap();

    write_private_file(
        &path,
        br#"{"version":"private-marker"}"#,
        "offline process settings",
    )
    .unwrap();
    let error = load_offline_process_configuration(&path).err().unwrap();
    assert!(matches!(
        error,
        OfflineProcessSettingsError::InvalidFormat(_)
    ));
    assert!(!format!("{error:?} {error}").contains("private-marker"));
    assert!(error.source().is_none());

    let error = load_offline_process_configuration(&path.join("child"))
        .err()
        .unwrap();
    assert!(matches!(
        error,
        OfflineProcessSettingsError::FileIo("inspect", _, _)
    ));
    assert!(error.source().unwrap().is::<io::Error>());
}

#[cfg(target_os = "linux")]
fn offline_process_roots(directory: &Path) -> (PathBuf, PathBuf) {
    let toolchain = directory.join("toolchain");
    let bin = toolchain.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let executable = std::env::current_exe().unwrap();
    fs::copy(&executable, bin.join("cargo")).unwrap();
    fs::copy(&executable, bin.join("rustc")).unwrap();
    let registry = directory.join("registry");
    fs::create_dir_all(&registry).unwrap();
    (toolchain, registry)
}

#[cfg(target_os = "linux")]
#[test]
fn offline_process_settings_round_trip_canonical_roots_in_a_private_versioned_file() {
    let directory = TempDir::new();
    let (toolchain, registry) = offline_process_roots(directory.path());
    let settings_path = directory.path().join("config/offline-process.json");

    save_offline_process_configuration(&settings_path, &toolchain, &registry).unwrap();
    let loaded = load_offline_process_configuration(&settings_path)
        .unwrap()
        .unwrap();

    assert_eq!(loaded.toolchain_root, fs::canonicalize(toolchain).unwrap());
    assert_eq!(loaded.registry_root, fs::canonicalize(registry).unwrap());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(settings_path).unwrap().permissions().mode() & 0o077,
            0
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn offline_process_settings_reject_unknown_duplicate_and_unsupported_fields() {
    let directory = TempDir::new();
    let (toolchain, registry) = offline_process_roots(directory.path());
    let settings_path = directory.path().join("config/offline-process.json");
    let toolchain = fs::canonicalize(toolchain).unwrap();
    let registry = fs::canonicalize(registry).unwrap();
    let toolchain = serde_json::to_string(&toolchain).unwrap();
    let registry = serde_json::to_string(&registry).unwrap();

    for contents in [
        format!(r#"{{"version":2,"toolchain_root":{toolchain},"registry_root":{registry}}}"#),
        format!(
            r#"{{"version":1,"toolchain_root":{toolchain},"registry_root":{registry},"network":true}}"#
        ),
        format!(
            r#"{{"version":1,"version":1,"toolchain_root":{toolchain},"registry_root":{registry}}}"#
        ),
    ] {
        write_private_file(
            &settings_path,
            contents.as_bytes(),
            "offline process settings",
        )
        .unwrap();
        assert!(load_offline_process_configuration(&settings_path).is_err());
        fs::remove_file(&settings_path).unwrap();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn offline_process_settings_reject_overlapping_roots_before_capture() {
    let directory = TempDir::new();
    let parent = directory.path().join("roots");
    let child = parent.join("registry");
    fs::create_dir_all(&child).unwrap();

    assert!(prepare_offline_process_configuration(&parent, &child, directory.path()).is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn offline_process_settings_reject_roots_containing_home_settings_on_save_and_load() {
    let directory = TempDir::new();
    let home = directory.path().join("home");
    let settings_directory = home.join(".config/rejentt");
    let settings_path = settings_directory.join(OFFLINE_PROCESS_FILE);
    let registry = directory.path().join("registry");
    fs::create_dir_all(&settings_directory).unwrap();
    fs::create_dir_all(&registry).unwrap();

    assert!(save_offline_process_configuration(&settings_path, &home, &registry).is_err());
    let home_alias = directory.path().join("home-alias");
    std::os::unix::fs::symlink(&home, &home_alias).unwrap();
    assert!(save_offline_process_configuration(&settings_path, &home_alias, &registry).is_err());

    let raw = OfflineProcessSettings {
        version: OFFLINE_PROCESS_SETTINGS_VERSION,
        toolchain_root: home.clone(),
        registry_root: registry,
    };
    write_private_file(
        &settings_path,
        &serde_json::to_vec(&raw).unwrap(),
        "offline process settings",
    )
    .unwrap();
    assert!(load_offline_process_configuration(&settings_path).is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn offline_process_settings_reject_roots_inside_private_config_on_save_and_load() {
    let directory = TempDir::new();
    let home = directory.path().join("home");
    let settings_directory = home.join(".config/rejentt");
    let settings_path = settings_directory.join(OFFLINE_PROCESS_FILE);
    let toolchain = settings_directory.join("toolchain");
    let registry = home.join("registry");
    fs::create_dir_all(&toolchain).unwrap();
    fs::create_dir_all(&settings_directory).unwrap();
    fs::create_dir_all(&registry).unwrap();

    assert!(save_offline_process_configuration(&settings_path, &toolchain, &registry).is_err());
    let toolchain_alias = home.join("toolchain-alias");
    std::os::unix::fs::symlink(&toolchain, &toolchain_alias).unwrap();
    assert!(
        save_offline_process_configuration(&settings_path, &toolchain_alias, &registry).is_err()
    );

    let raw = OfflineProcessSettings {
        version: OFFLINE_PROCESS_SETTINGS_VERSION,
        toolchain_root: toolchain.clone(),
        registry_root: registry,
    };
    write_private_file(
        &settings_path,
        &serde_json::to_vec(&raw).unwrap(),
        "offline process settings",
    )
    .unwrap();
    assert!(load_offline_process_configuration(&settings_path).is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn offline_process_settings_resolve_symlinked_roots_and_allow_home_siblings() {
    use std::os::unix::fs::symlink;

    let directory = TempDir::new();
    let home = directory.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let (toolchain, registry) = offline_process_roots(&home);
    let settings_directory = home.join(".config/rejentt");
    fs::create_dir_all(&settings_directory).unwrap();
    let settings_path = settings_directory.join(OFFLINE_PROCESS_FILE);
    let toolchain_alias = home.join("toolchain-alias");
    symlink(&toolchain, &toolchain_alias).unwrap();

    save_offline_process_configuration(&settings_path, &toolchain_alias, &registry).unwrap();
    let loaded = load_offline_process_configuration(&settings_path)
        .unwrap()
        .unwrap();
    assert_eq!(loaded.toolchain_root, fs::canonicalize(toolchain).unwrap());
    assert_eq!(loaded.registry_root, fs::canonicalize(registry).unwrap());

    let config_alias = directory.path().join("config-alias");
    symlink(home.join(".config"), &config_alias).unwrap();
    let aliased_settings_path = config_alias.join("rejentt").join(OFFLINE_PROCESS_FILE);
    assert!(save_offline_process_configuration(
        &aliased_settings_path,
        &home,
        &home.join("registry")
    )
    .is_err());
}

#[cfg(unix)]
#[test]
fn permission_mode_io_errors_preserve_the_source() {
    let directory = TempDir::new();
    let regular_file = directory.path().join("not-a-directory");
    fs::write(&regular_file, b"file").unwrap();
    let path = regular_file.join(PERMISSION_MODE_FILE);

    let error = load_permission_mode(&path).unwrap_err();
    assert!(matches!(
        &error,
        PermissionModeSettingsError::Io {
            action: SettingsIoAction::Inspect,
            path: error_path,
            source,
        } if error_path == &path && source.kind() == io::ErrorKind::NotADirectory
    ));
    assert!(std::error::Error::source(&error).is_some());
    assert_eq!(
        error.to_string(),
        format!(
            "cannot inspect permission settings '{}': {}",
            path.display(),
            io::ErrorKind::NotADirectory
        )
    );
}

#[cfg(unix)]
#[test]
fn permission_mode_parent_inspection_errors_preserve_the_source() {
    use std::os::unix::fs::symlink;

    let directory = TempDir::new();
    let actual_directory = directory.path().join("actual");
    fs::create_dir(&actual_directory).unwrap();
    let actual_path = actual_directory.join(PERMISSION_MODE_FILE);
    save_permission_mode(&actual_path, PermissionMode::Ask).unwrap();
    let parent_alias = directory.path().join("alias");
    symlink(&actual_directory, &parent_alias).unwrap();
    let path = parent_alias.join(PERMISSION_MODE_FILE);

    let error = load_permission_mode(&path).unwrap_err();
    assert!(matches!(
        &error,
        PermissionModeSettingsError::Permissions(PrivatePermissionsError::Io {
            action: "cannot inspect user configuration directory",
            path: error_path,
            ..
        }) if error_path == &parent_alias
    ));
    let permission_source = std::error::Error::source(&error).unwrap();
    assert!(std::error::Error::source(permission_source)
        .unwrap()
        .downcast_ref::<io::Error>()
        .is_some());
}

#[test]
fn previous_user_settings_are_moved_to_the_canonical_directory_intact() {
    let directory = TempDir::new();
    let xdg = directory.path().join("xdg");
    let previous = xdg.join("krypper");
    fs::create_dir_all(previous.join("nvidia-nim")).unwrap();
    let files = [
        ("config.toml", b"provider = \"openai\"\n".as_slice()),
        ("credentials.json", b"encrypted credentials".as_slice()),
        ("permission-mode", b"risk-based".as_slice()),
        ("provider-profiles.json", b"provider profiles".as_slice()),
        (
            "nvidia-nim/credentials.json",
            b"separate credentials".as_slice(),
        ),
    ];
    for (name, bytes) in files {
        fs::write(previous.join(name), bytes).unwrap();
    }

    migrate_previous_user_settings_from(Some(xdg.clone().into_os_string()), None, None, None)
        .unwrap();

    let canonical = xdg.join("rejentt");
    for (name, bytes) in files {
        assert_eq!(fs::read(canonical.join(name)).unwrap(), bytes);
    }
    assert!(!previous.exists());
}

#[test]
fn settings_directory_collision_preserves_both_copies_and_stops_migration() {
    let directory = TempDir::new();
    let xdg = directory.path().join("xdg");
    let previous = xdg.join("krypper");
    let canonical = xdg.join("rejentt");
    fs::create_dir_all(&previous).unwrap();
    fs::create_dir_all(&canonical).unwrap();
    fs::write(previous.join("config.toml"), b"previous settings").unwrap();
    fs::write(canonical.join("config.toml"), b"canonical settings").unwrap();

    let error = migrate_previous_user_settings_from(Some(xdg.into_os_string()), None, None, None)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(
        fs::read(previous.join("config.toml")).unwrap(),
        b"previous settings"
    );
    assert_eq!(
        fs::read(canonical.join("config.toml")).unwrap(),
        b"canonical settings"
    );
}

#[test]
fn previous_explicit_config_override_keeps_its_file_and_location() {
    let directory = TempDir::new();
    let xdg = directory.path().join("xdg");
    fs::create_dir_all(&xdg).unwrap();
    let previous = directory.path().join("project-config.toml");
    fs::write(&previous, b"provider = \"anthropic\"\nmodel = \"claude\"\n").unwrap();

    let effective = migrate_previous_user_settings_from(
        Some(xdg.clone().into_os_string()),
        None,
        Some(previous.clone().into_os_string()),
        None,
    )
    .unwrap();

    assert_eq!(effective.as_deref(), Some(previous.as_path()));
    assert_eq!(
        fs::read(&previous).unwrap(),
        b"provider = \"anthropic\"\nmodel = \"claude\"\n"
    );
}

#[test]
fn config_override_inside_moved_settings_directory_is_remapped_without_changing_data() {
    let directory = TempDir::new();
    let xdg = directory.path().join("xdg");
    let previous_directory = xdg.join("krypper");
    fs::create_dir_all(&previous_directory).unwrap();
    let previous_config = previous_directory.join("project-config.toml");
    let contents = b"provider = \"anthropic\"\nmodel = \"claude\"\n";
    fs::write(&previous_config, contents).unwrap();

    let effective = migrate_previous_user_settings_from(
        Some(xdg.clone().into_os_string()),
        None,
        None,
        Some(previous_config.into_os_string()),
    )
    .unwrap();

    let canonical_config = xdg.join("rejentt/project-config.toml");
    assert_eq!(effective.as_deref(), Some(canonical_config.as_path()));
    assert_eq!(fs::read(canonical_config).unwrap(), contents);
    assert!(!previous_directory.exists());
}

#[test]
fn current_config_override_wins_without_moving_either_override_file() {
    let directory = TempDir::new();
    let xdg = directory.path().join("xdg");
    let previous_config = directory.path().join("legacy-project-config.toml");
    let current_config = directory.path().join("project-config.toml");
    fs::write(&previous_config, b"legacy override").unwrap();
    fs::write(&current_config, b"current override").unwrap();

    let effective = migrate_previous_user_settings_from(
        Some(xdg.into_os_string()),
        None,
        Some(previous_config.clone().into_os_string()),
        Some(current_config.clone().into_os_string()),
    )
    .unwrap();

    assert_eq!(effective.as_deref(), Some(current_config.as_path()));
    assert_eq!(fs::read(previous_config).unwrap(), b"legacy override");
    assert_eq!(fs::read(current_config).unwrap(), b"current override");
}

#[test]
fn concurrent_settings_migrations_preserve_the_complete_directory() {
    let directory = TempDir::new();
    let xdg = directory.path().join("xdg");
    let previous = xdg.join("krypper");
    fs::create_dir_all(&previous).unwrap();
    fs::write(previous.join("config.toml"), b"provider = \"openai\"\n").unwrap();
    fs::write(previous.join("credentials.json"), b"encrypted credentials").unwrap();

    std::thread::scope(|scope| {
        let xdg_a = xdg.clone();
        let first = scope.spawn(move || {
            migrate_previous_user_settings_from(Some(xdg_a.into_os_string()), None, None, None)
        });
        let xdg_b = xdg.clone();
        let second = scope.spawn(move || {
            migrate_previous_user_settings_from(Some(xdg_b.into_os_string()), None, None, None)
        });
        first.join().unwrap().unwrap();
        second.join().unwrap().unwrap();
    });

    let canonical = xdg.join("rejentt");
    assert_eq!(
        fs::read(canonical.join("config.toml")).unwrap(),
        b"provider = \"openai\"\n"
    );
    assert_eq!(
        fs::read(canonical.join("credentials.json")).unwrap(),
        b"encrypted credentials"
    );
    assert!(!previous.exists());
}

#[test]
fn saved_credentials_round_trip_and_error_without_secret_disclosure() {
    let directory = TempDir::new();
    let path = directory.path().join("rejentt").join(CREDENTIALS_FILE);
    let secret = "test-token-never-print";
    let mut credentials = CredentialStore::empty();
    credentials.insert("OPENAI_API_KEY", secret.to_owned());
    save_credentials(&path, &mut credentials).unwrap();

    let serialized = fs::read(&path).unwrap();
    assert!(!String::from_utf8_lossy(&serialized).contains(secret));
    assert!(CredentialsEnvelope::parse(&serialized).is_ok());
    let loaded = load_credentials(&path).unwrap().unwrap();
    assert_eq!(loaded.get("OPENAI_API_KEY"), Some(secret));
    fs::write(&path, b"not json").unwrap();
    let error = match load_credentials(&path) {
        Err(error) => error,
        Ok(_) => panic!("invalid credentials must fail to load"),
    };
    assert!(matches!(error, CredentialStoreError::InvalidJson(_)));
    assert!(!error.to_string().contains(secret));
    assert_eq!(
        error.to_string(),
        format!(
            "credential store '{}' is invalid JSON; run `rejentt setup` to replace it",
            path.display()
        )
    );
}

#[test]
fn encrypted_credentials_from_the_previous_identity_migrate_without_data_loss() {
    let directory = TempDir::new();
    let path = directory.path().join("rejentt").join(CREDENTIALS_FILE);
    let key_store = TestKeyStore::default();
    let writer = PrivateCredentialFileWriter;
    let key_reference = uuid::Uuid::new_v4().to_string();
    let key = [47_u8; 32];
    key_store.store(&key_reference, &key).unwrap();
    let mut old_values = BTreeMap::new();
    old_values.insert("OPENAI_API_KEY".to_owned(), "existing-secret".to_owned());
    old_values.insert(
        "KRYPPER_PROVIDER_MY_WORKER_API_KEY".to_owned(),
        "profile-secret".to_owned(),
    );
    let plaintext = SecretBytes::new(serde_json::to_vec(&old_values).unwrap());
    let old_envelope = credential_vault::encrypt_with_format(
        "krypper-credential-vault",
        &key,
        &key_reference,
        credential_vault::create_nonce().unwrap().as_slice(),
        plaintext,
    )
    .unwrap();
    let old_bytes = credential_vault::serialize_envelope(&old_envelope).unwrap();
    write_private_file(&path, &old_bytes, "credential store").unwrap();

    let interrupted = match load_credentials_using(
        &path,
        &key_store,
        open_private_file,
        &FailBeforeCredentialReplace,
    ) {
        Err(error) => error,
        Ok(_) => panic!("a failed migration write must stop credential loading"),
    };
    assert!(matches!(
        interrupted,
        CredentialStoreError::TransactionInterrupted(_)
    ));
    assert_eq!(fs::read(&path).unwrap(), old_bytes);
    assert_eq!(key_store.retrieve(&key_reference).unwrap().as_slice(), key);

    let loaded = load_credentials_using(&path, &key_store, open_private_file, &writer)
        .unwrap()
        .unwrap();
    assert_eq!(loaded.get("OPENAI_API_KEY"), Some("existing-secret"));
    assert_eq!(
        loaded.get("REJENTT_PROVIDER_MY_WORKER_API_KEY"),
        Some("profile-secret")
    );
    let migrated = CredentialsEnvelope::parse(&fs::read(&path).unwrap()).unwrap();
    assert!(!migrated.needs_identity_migration());
    let migrated_key = key_store.retrieve(&key_reference).unwrap();
    let decrypted = credential_vault::decrypt(&migrated, migrated_key.as_slice()).unwrap();
    let migrated_values: BTreeMap<String, String> =
        serde_json::from_slice(decrypted.as_slice()).unwrap();
    assert_eq!(
        migrated_values,
        BTreeMap::from([
            ("OPENAI_API_KEY".to_owned(), "existing-secret".to_owned()),
            (
                "REJENTT_PROVIDER_MY_WORKER_API_KEY".to_owned(),
                "profile-secret".to_owned()
            ),
        ])
    );
}

#[test]
fn plaintext_provider_credentials_are_renamed_only_in_the_explicit_migration_view() {
    let directory = TempDir::new();
    let path = directory.path().join("credentials.json");
    let original = br#"{"KRYPPER_PROVIDER_MY_WORKER_API_KEY":"profile-secret","OPENAI_API_KEY":"existing-secret"}"#;
    write_private_file(&path, original, "credential store").unwrap();

    let credentials = load_legacy_credentials(&path).unwrap();

    assert_eq!(credentials.get("OPENAI_API_KEY"), Some("existing-secret"));
    assert_eq!(
        credentials.get("REJENTT_PROVIDER_MY_WORKER_API_KEY"),
        Some("profile-secret")
    );
    assert_eq!(fs::read(&path).unwrap(), original);
}

#[test]
fn colliding_legacy_and_current_provider_names_fail_without_replacing_the_document() {
    let directory = TempDir::new();
    let path = directory.path().join("credentials.json");
    let original = br#"{"KRYPPER_PROVIDER_MY_WORKER_API_KEY":"old-secret","REJENTT_PROVIDER_MY_WORKER_API_KEY":"new-secret"}"#;
    write_private_file(&path, original, "credential store").unwrap();

    let error = credential_error(load_legacy_credentials(&path));

    assert!(matches!(error, CredentialStoreError::InvalidValue(_)));
    assert_eq!(fs::read(&path).unwrap(), original);
}

#[test]
fn encrypted_provider_name_collision_preserves_the_previous_envelope_and_key() {
    let directory = TempDir::new();
    let path = directory.path().join(CREDENTIALS_FILE);
    let key_store = TestKeyStore::default();
    let key_reference = uuid::Uuid::new_v4().to_string();
    let key = [62_u8; 32];
    key_store.store(&key_reference, &key).unwrap();
    let values = BTreeMap::from([
        (
            "KRYPPER_PROVIDER_MY_WORKER_API_KEY".to_owned(),
            "old-secret".to_owned(),
        ),
        (
            "REJENTT_PROVIDER_MY_WORKER_API_KEY".to_owned(),
            "new-secret".to_owned(),
        ),
    ]);
    let envelope = credential_vault::encrypt_with_format(
        "krypper-credential-vault",
        &key,
        &key_reference,
        credential_vault::create_nonce().unwrap().as_slice(),
        SecretBytes::new(serde_json::to_vec(&values).unwrap()),
    )
    .unwrap();
    let original = credential_vault::serialize_envelope(&envelope).unwrap();
    write_private_file(&path, &original, "credential store").unwrap();

    let error = credential_error(load_credentials_using(
        &path,
        &key_store,
        open_private_file,
        &PrivateCredentialFileWriter,
    ));

    assert!(matches!(error, CredentialStoreError::InvalidValue(_)));
    assert_eq!(fs::read(&path).unwrap(), original);
    assert_eq!(key_store.retrieve(&key_reference).unwrap().as_slice(), key);
}

#[test]
fn updates_rotate_the_key_and_removal_revokes_it() {
    let directory = TempDir::new();
    let path = directory.path().join("rejentt").join(CREDENTIALS_FILE);
    let key_store = TestKeyStore::default();
    let writer = PrivateCredentialFileWriter;
    let mut credentials = credentials_with_secret("first-key");

    save_credentials_using(&path, &mut credentials, &key_store, &writer, false).unwrap();
    let first_reference = credentials.key_reference.clone().unwrap();
    assert_eq!(key_store.key_count(), 1);

    credentials.insert("OPENAI_API_KEY", "rotated-key".to_owned());
    save_credentials_using(&path, &mut credentials, &key_store, &writer, false).unwrap();
    let second_reference = credentials.key_reference.clone().unwrap();
    assert_ne!(first_reference, second_reference);
    assert_eq!(key_store.key_count(), 1);
    assert_eq!(
        load_credentials_using(&path, &key_store, open_private_file, &writer)
            .unwrap()
            .unwrap()
            .get("OPENAI_API_KEY"),
        Some("rotated-key")
    );

    remove_credentials_unlocked(&path, Some(second_reference), &key_store, &writer).unwrap();
    assert!(!path.exists());
    assert_eq!(key_store.key_count(), 0);
}

#[test]
fn unavailable_or_missing_vault_key_never_falls_back_to_plaintext() {
    let directory = TempDir::new();
    let path = directory.path().join("rejentt").join(CREDENTIALS_FILE);
    let key_store = TestKeyStore::default();
    let writer = PrivateCredentialFileWriter;
    let mut credentials = credentials_with_secret("saved-secret");
    save_credentials_using(&path, &mut credentials, &key_store, &writer, false).unwrap();
    let serialized = fs::read(&path).unwrap();

    let locked_store = TestKeyStore {
        keys: Mutex::new(HashMap::new()),
        locked: true,
    };
    let locked = credential_error(load_credentials_using(
        &path,
        &locked_store,
        open_private_file,
        &writer,
    ));
    assert!(matches!(locked, CredentialStoreError::VaultUnavailable));
    assert_eq!(fs::read(&path).unwrap(), serialized);

    let reference = credentials.key_reference.as_deref().unwrap();
    key_store.delete(reference).unwrap();
    let missing = credential_error(load_credentials_using(
        &path,
        &key_store,
        open_private_file,
        &writer,
    ));
    assert!(matches!(missing, CredentialStoreError::MissingVaultKey(_)));
    assert_eq!(fs::read(&path).unwrap(), serialized);
}

#[test]
fn encrypted_references_are_scoped_to_the_key_that_created_them() {
    let directory = TempDir::new();
    let first_path = directory.path().join("first/credentials.json");
    let second_path = directory.path().join("second/credentials.json");
    let key_store = TestKeyStore::default();
    let writer = PrivateCredentialFileWriter;
    let mut first = credentials_with_secret("first-vault-secret");
    let mut second = credentials_with_secret("second-vault-secret");
    save_credentials_using(&first_path, &mut first, &key_store, &writer, false).unwrap();
    save_credentials_using(&second_path, &mut second, &key_store, &writer, false).unwrap();
    assert_ne!(
        first.key_reference.as_deref(),
        second.key_reference.as_deref()
    );
    assert_eq!(key_store.key_count(), 2);

    let mut first_envelope: serde_json::Value =
        serde_json::from_slice(&fs::read(&first_path).unwrap()).unwrap();
    first_envelope["key_reference"] = second.key_reference.clone().unwrap().into();
    write_private_file(
        &first_path,
        &serde_json::to_vec(&first_envelope).unwrap(),
        "credential store",
    )
    .unwrap();
    let error = credential_error(load_credentials_using(
        &first_path,
        &key_store,
        open_private_file,
        &writer,
    ));
    assert!(matches!(
        error,
        CredentialStoreError::AuthenticationFailed(_)
    ));
}

#[test]
fn tampered_ciphertext_is_rejected_without_secret_disclosure() {
    let directory = TempDir::new();
    let path = directory.path().join("rejentt").join(CREDENTIALS_FILE);
    let key_store = TestKeyStore::default();
    let writer = PrivateCredentialFileWriter;
    let mut credentials = credentials_with_secret("tamper-test-secret");
    save_credentials_using(&path, &mut credentials, &key_store, &writer, false).unwrap();

    let mut envelope: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).unwrap()).expect("encrypted envelope is JSON");
    let ciphertext = envelope["ciphertext"]
        .as_str()
        .expect("ciphertext field is a string")
        .to_owned();
    let replacement = if ciphertext.starts_with('A') {
        'B'
    } else {
        'A'
    };
    envelope["ciphertext"] = format!("{replacement}{}", &ciphertext[1..]).into();
    write_private_file(
        &path,
        &serde_json::to_vec(&envelope).unwrap(),
        "credential store",
    )
    .unwrap();

    let error = credential_error(load_credentials_using(
        &path,
        &key_store,
        open_private_file,
        &writer,
    ));
    assert!(matches!(
        error,
        CredentialStoreError::AuthenticationFailed(_)
    ));
    assert!(!error.to_string().contains("tamper-test-secret"));
}

#[test]
fn interrupted_migration_before_replacement_preserves_plaintext_and_cleans_new_key() {
    let directory = TempDir::new();
    let path = directory.path().join("rejentt").join(CREDENTIALS_FILE);
    let mut legacy = BTreeMap::new();
    legacy.insert("OPENAI_API_KEY".to_owned(), "legacy-secret".to_owned());
    let original = serde_json::to_vec(&legacy).unwrap();
    write_private_file(&path, &original, "credential store").unwrap();
    let mut credentials = CredentialStore {
        values: legacy,
        key_reference: None,
    };
    let key_store = TestKeyStore::default();

    let error = save_credentials_using(
        &path,
        &mut credentials,
        &key_store,
        &FailBeforeCredentialReplace,
        true,
    )
    .unwrap_err();

    assert!(matches!(
        error,
        CredentialStoreError::TransactionInterrupted(_)
    ));
    assert_eq!(fs::read(&path).unwrap(), original);
    assert_eq!(key_store.key_count(), 0);
    assert!(!credential_journal_path(&path).exists());
}

#[test]
fn next_load_recovers_a_committed_file_after_sync_uncertainty() {
    let directory = TempDir::new();
    let path = directory.path().join("rejentt").join(CREDENTIALS_FILE);
    let key_store = TestKeyStore::default();
    let private_writer = PrivateCredentialFileWriter;
    let mut credentials = credentials_with_secret("interrupted-rotation");

    let error = save_credentials_using(
        &path,
        &mut credentials,
        &key_store,
        &CommitThenReportSyncFailure,
        false,
    )
    .unwrap_err();

    assert!(matches!(
        error,
        CredentialStoreError::TransactionInterrupted(_)
    ));
    assert!(credential_journal_path(&path).exists());
    let loaded = load_credentials_using(&path, &key_store, open_private_file, &private_writer)
        .unwrap()
        .unwrap();
    assert_eq!(loaded.get("OPENAI_API_KEY"), Some("interrupted-rotation"));
    assert!(!credential_journal_path(&path).exists());
    assert_eq!(key_store.key_count(), 1);
}

#[cfg(unix)]
#[test]
fn saved_credentials_and_parent_directory_have_private_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let directory = TempDir::new();
    let path = directory.path().join("rejentt").join(CREDENTIALS_FILE);
    let mut credentials = CredentialStore::empty();
    credentials.insert("OPENAI_API_KEY", "test-token".to_owned());
    save_credentials(&path, &mut credentials).unwrap();

    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
}

#[test]
fn model_defaults_are_written_without_secrets() {
    let directory = TempDir::new();
    let path = directory.path().join("rejentt").join("config.toml");
    save_model_defaults(&path, "openai", "gpt-4.1").unwrap();
    let contents = fs::read_to_string(path).unwrap();
    assert_eq!(contents, "provider = \"openai\"\nmodel = \"gpt-4.1\"\n");
    assert!(!contents.contains("API_KEY"));
}

#[test]
fn routing_model_configuration_round_trips_optional_settings() {
    let directory = TempDir::new();
    let path = directory.path().join("rejentt").join("config.toml");

    save_model_configuration(
        &path,
        "openai",
        "gpt-4.1",
        RoutingMode::Automatic,
        true,
        Some(25_000),
    )
    .unwrap();

    let defaults = super::super::config::load_model_defaults(&path)
        .unwrap()
        .expect("saved routing defaults");
    assert_eq!(defaults.provider.as_deref(), Some("openai"));
    assert_eq!(defaults.model, "gpt-4.1");
    assert_eq!(defaults.routing_mode, RoutingMode::Automatic);
    assert!(defaults.allow_cross_provider_data_transfer);
    assert_eq!(defaults.fallback_budget_micro_usd, Some(25_000));
}

#[test]
fn model_defaults_round_trip_quotes_and_backslashes() {
    let directory = TempDir::new();
    let path = directory.path().join("rejentt").join("config.toml");
    let model = r#"model "quoted" \\ path"#;

    save_model_defaults(&path, "openai", model).unwrap();

    let defaults = super::super::config::load_model_defaults(&path)
        .unwrap()
        .expect("saved model defaults");
    assert_eq!(defaults.model, model);
}

#[cfg(unix)]
#[test]
fn rejects_private_file_metadata_owned_by_another_user() {
    use std::os::unix::fs::MetadataExt;

    let directory = TempDir::new();
    let path = directory.path().join("rejentt").join(CREDENTIALS_FILE);
    let mut credentials = CredentialStore::empty();
    credentials.insert("OPENAI_API_KEY", "test-token".to_owned());
    save_credentials(&path, &mut credentials).unwrap();
    let opened = open_private_file(&path).unwrap();
    let metadata = opened.metadata().unwrap();
    let another_uid = metadata.uid().wrapping_add(1);

    let error = ensure_private_metadata_for_user(&path, &metadata, another_uid, "credential store")
        .unwrap_err();

    assert!(error.to_string().contains("not owned by the current user"));
}

#[cfg(unix)]
#[test]
fn opening_a_fifo_does_not_block_before_descriptor_validation() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let directory = TempDir::new();
    let path = directory.path().join("credential-store");
    let encoded_path = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: `encoded_path` is NUL-terminated and `mkfifo` does not retain it.
    let result = unsafe { libc::mkfifo(encoded_path.as_ptr(), 0o600) };
    assert_eq!(result, 0, "create FIFO fixture");

    let opened = open_private_file(&path).expect("nonblocking FIFO open");

    assert!(!opened.metadata().unwrap().is_file());
}

#[cfg(unix)]
#[test]
fn credential_permissions_are_checked_on_the_opened_file() {
    use std::os::unix::fs::PermissionsExt;

    let directory = TempDir::new();
    let path = directory.path().join("rejentt").join(CREDENTIALS_FILE);
    let mut credentials = CredentialStore::empty();
    credentials.insert("OPENAI_API_KEY", "test-token".to_owned());
    save_credentials(&path, &mut credentials).unwrap();

    let result = super::load_credentials_with_open_file(&path, |path| {
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
        open_private_file(path)
    });

    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("opened credential file with unsafe permissions must be rejected"),
    };
    assert!(std::error::Error::source(&error)
        .unwrap()
        .is::<PrivatePermissionsError>());
    assert!(error.to_string().contains("accessible by other users"));
}

#[test]
fn journal_write_failure_retains_the_private_write_outcome() {
    let directory = TempDir::new();
    let path = directory.path().join("credentials.json");
    fs::create_dir(credential_journal_path(&path)).unwrap();
    let journal = CredentialTransaction {
        version: CREDENTIAL_TRANSACTION_VERSION,
        old_key_reference: None,
        new_key_reference: None,
    };
    let error =
        write_credential_journal(&path, &journal, &PrivateCredentialFileWriter).unwrap_err();
    assert_eq!(
        error.to_string(),
        CredentialStoreError::TransactionInterrupted(path.clone()).to_string()
    );
    assert!(matches!(
        std::error::Error::source(&error)
            .and_then(|cause| cause.downcast_ref::<PrivateFileWriteError>()),
        Some(PrivateFileWriteError::BeforeCommit { .. })
    ));
    assert!(!path.exists());
}

#[test]
fn reports_a_directory_sync_failure_after_the_file_was_saved() {
    let directory = TempDir::new();
    let path = directory.path().join("rejentt").join("config.toml");
    let mut sync_calls = 0;

    let error = write_private_file_with_outcome(
        &path,
        b"saved contents",
        "model configuration",
        |parent| {
            sync_calls += 1;
            assert_eq!(parent, path.parent().unwrap());
            assert_eq!(fs::read(&path).unwrap(), b"saved contents");
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        },
    )
    .unwrap_err();

    assert_eq!(sync_calls, 1);
    assert!(matches!(error, PrivateFileWriteError::AfterCommit { .. }));
    assert!(error.to_string().contains("saved"));
    assert!(error.to_string().contains("sync"));
    assert_eq!(fs::read(path).unwrap(), b"saved contents");
}

#[test]
fn nvidia_interrupted_save_never_replays_against_shared_credentials() {
    for shared_exists in [false, true] {
        let directory = TempDir::new();
        let root = directory.path().join("rejentt");
        let paths = UserSettingsPaths {
            model: root.join("config.toml"),
            credentials: root.join(CREDENTIALS_FILE),
            permission_mode: root.join(PERMISSION_MODE_FILE),
            provider_profiles: root.join(PROVIDER_PROFILES_FILE),
            model_evidence: root.join(MODEL_EVIDENCE_FILE),
            model_evidence_key: root.join(MODEL_EVIDENCE_KEY_FILE),
            offline_process: root.join(OFFLINE_PROCESS_FILE),
        };
        let key_store = TestKeyStore::default();
        let writer = PrivateCredentialFileWriter;
        if shared_exists {
            save_credentials_using(
                &paths.credentials,
                &mut credentials_with_secret("synthetic-existing"),
                &key_store,
                &writer,
                false,
            )
            .unwrap();
        }
        let shared_before = fs::read(&paths.credentials).ok();
        let nvidia = paths.nvidia_nim_credentials();
        let mut credential = CredentialStore::empty();
        credential.insert(
            NVIDIA_NIM_API_KEY,
            "synthetic-interrupted-nvidia".to_owned(),
        );
        let result = save_credentials_using(
            &nvidia,
            &mut credential,
            &key_store,
            &CommitThenReportSyncFailure,
            false,
        );
        assert!(matches!(
            result,
            Err(CredentialStoreError::TransactionInterrupted(_))
        ));
        assert!(credential_journal_path(&nvidia).exists());

        let shared =
            load_credentials_using(&paths.credentials, &key_store, open_private_file, &writer)
                .expect("shared reader must not see NVIDIA journal");
        assert_eq!(shared.is_some(), shared_exists);
        assert_eq!(fs::read(&paths.credentials).ok(), shared_before);
        assert!(
            credential_journal_path(&nvidia).exists(),
            "only the NVIDIA reader can recover its journal"
        );
        let recovered = load_credentials_using(&nvidia, &key_store, open_private_file, &writer)
            .unwrap()
            .unwrap();
        assert!(recovered.get(NVIDIA_NIM_API_KEY) == Some("synthetic-interrupted-nvidia"));
        assert!(!credential_journal_path(&nvidia).exists());
        assert_eq!(key_store.key_count(), 1 + usize::from(shared_exists));
    }
}

#[test]
fn nvidia_reset_error_does_not_prevent_unrelated_security_cleanup() {
    let directory = TempDir::new();
    let root = directory.path().join("rejentt");
    let paths = UserSettingsPaths {
        model: root.join("config.toml"),
        credentials: root.join(CREDENTIALS_FILE),
        permission_mode: root.join(PERMISSION_MODE_FILE),
        provider_profiles: root.join(PROVIDER_PROFILES_FILE),
        model_evidence: root.join(MODEL_EVIDENCE_FILE),
        model_evidence_key: root.join(MODEL_EVIDENCE_KEY_FILE),
        offline_process: root.join(OFFLINE_PROCESS_FILE),
    };
    save_credentials(
        &paths.credentials,
        &mut credentials_with_secret("synthetic-reset-key"),
    )
    .unwrap();
    for file in [
        &paths.model,
        &paths.provider_profiles,
        &paths.model_evidence,
        &paths.model_evidence_key,
        &paths.offline_process,
        &paths.permission_mode,
    ] {
        fs::write(file, b"synthetic-settings").unwrap();
    }
    let broken_store = paths.nvidia_nim_credentials();
    fs::create_dir_all(&broken_store).unwrap();

    let error = remove_settings(&paths).unwrap_err();
    assert!(
        matches!(error, SettingsResetError::Credentials(CredentialStoreError::NotRegularFile(ref path)) if path == &broken_store)
    );
    for file in [
        &paths.credentials,
        &paths.model,
        &paths.provider_profiles,
        &paths.model_evidence,
        &paths.model_evidence_key,
        &paths.offline_process,
        &paths.permission_mode,
    ] {
        assert!(
            !file.exists(),
            "unrelated settings should be removed: {}",
            file.display()
        );
    }
    assert!(
        broken_store.is_dir(),
        "do not silently remove or ignore the unsupported store"
    );
}

#[test]
fn nvidia_reset_clears_both_vaults_before_removing_permission_settings() {
    let directory = TempDir::new();
    let root = directory.path().join("rejentt");
    let paths = UserSettingsPaths {
        model: root.join("config.toml"),
        credentials: root.join(CREDENTIALS_FILE),
        permission_mode: root.join(PERMISSION_MODE_FILE),
        provider_profiles: root.join(PROVIDER_PROFILES_FILE),
        model_evidence: root.join(MODEL_EVIDENCE_FILE),
        model_evidence_key: root.join(MODEL_EVIDENCE_KEY_FILE),
        offline_process: root.join(OFFLINE_PROCESS_FILE),
    };
    save_credentials(
        &paths.credentials,
        &mut credentials_with_secret("synthetic-shared-reset"),
    )
    .unwrap();
    let nvidia = paths.nvidia_nim_credentials();
    let mut values = CredentialStore::empty();
    values.insert(NVIDIA_NIM_API_KEY, "synthetic-isolated-reset".to_owned());
    save_credentials(&nvidia, &mut values).unwrap();
    fs::create_dir(&paths.permission_mode).unwrap();

    let error = remove_settings(&paths).unwrap_err();
    assert!(matches!(error, SettingsResetError::File(_)));
    assert!(error.to_string().contains("permission settings"));
    assert!(paths.permission_mode.is_dir());
    assert!(load_credentials(&paths.credentials).unwrap().is_none());
    assert!(load_credentials(&nvidia).unwrap().is_none());
}

#[test]
fn nvidia_reset_reports_vault_and_settings_cleanup_errors_together() {
    let directory = TempDir::new();
    let root = directory.path().join("rejentt");
    let paths = UserSettingsPaths {
        model: root.join("config.toml"),
        credentials: root.join(CREDENTIALS_FILE),
        permission_mode: root.join(PERMISSION_MODE_FILE),
        provider_profiles: root.join(PROVIDER_PROFILES_FILE),
        model_evidence: root.join(MODEL_EVIDENCE_FILE),
        model_evidence_key: root.join(MODEL_EVIDENCE_KEY_FILE),
        offline_process: root.join(OFFLINE_PROCESS_FILE),
    };
    save_credentials(
        &paths.credentials,
        &mut credentials_with_secret("synthetic-shared-reset"),
    )
    .unwrap();
    let broken_store = paths.nvidia_nim_credentials();
    fs::create_dir_all(&broken_store).unwrap();
    fs::create_dir(&paths.permission_mode).unwrap();

    let diagnostic = remove_settings(&paths).unwrap_err().to_string();
    assert!(
        diagnostic.contains(&broken_store.display().to_string()),
        "{diagnostic}"
    );
    assert!(diagnostic.contains("permission settings"), "{diagnostic}");
    assert!(load_credentials(&paths.credentials).unwrap().is_none());
    assert!(broken_store.is_dir());
}

#[test]
fn nvidia_reset_reports_unusable_serialization_lock_without_changes() {
    let directory = TempDir::new();
    let root = directory.path().join("rejentt");
    let paths = UserSettingsPaths {
        model: root.join("config.toml"),
        credentials: root.join(CREDENTIALS_FILE),
        permission_mode: root.join(PERMISSION_MODE_FILE),
        provider_profiles: root.join(PROVIDER_PROFILES_FILE),
        model_evidence: root.join(MODEL_EVIDENCE_FILE),
        model_evidence_key: root.join(MODEL_EVIDENCE_KEY_FILE),
        offline_process: root.join(OFFLINE_PROCESS_FILE),
    };
    save_credentials(
        &paths.credentials,
        &mut credentials_with_secret("synthetic-guarded-reset"),
    )
    .unwrap();
    fs::write(&paths.model, b"synthetic-defaults").unwrap();
    let lock = root.join("provider-settings.lock");
    fs::create_dir(&lock).unwrap();

    let error = remove_settings(&paths).unwrap_err();
    assert!(matches!(error, SettingsResetError::Credentials(_)));
    assert!(error.to_string().contains("provider-settings.lock"));
    assert!(paths.credentials.is_file());
    assert_eq!(fs::read(&paths.model).unwrap(), b"synthetic-defaults");
    assert!(lock.is_dir());
}

#[test]
fn nvidia_reset_waits_for_the_first_credential_writer() {
    use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
    use std::thread;
    use std::time::{Duration, Instant};

    struct PauseBeforeJournal {
        entered: Sender<()>,
        resume: Receiver<()>,
        model: PathBuf,
    }

    impl CredentialFileWriter for PauseBeforeJournal {
        fn write_journal(&self, path: &Path, bytes: &[u8]) -> Result<(), PrivateFileWriteError> {
            self.entered.send(()).unwrap();
            self.resume.recv_timeout(Duration::from_secs(10)).unwrap();
            PrivateCredentialFileWriter.write_journal(path, bytes)
        }

        fn write_document(&self, path: &Path, bytes: &[u8]) -> Result<(), PrivateFileWriteError> {
            PrivateCredentialFileWriter.write_document(path, bytes)?;
            save_model_configuration(
                &self.model,
                "nvidia_nim",
                "nvidia/test-model",
                super::super::config::RoutingMode::Manual,
                false,
                None,
            )
            .expect("publish synthetic model defaults while the writer holds its lock");
            Ok(())
        }
    }

    let directory = TempDir::new();
    let root = directory.path().join("rejentt");
    let paths = UserSettingsPaths {
        model: root.join("config.toml"),
        credentials: root.join(CREDENTIALS_FILE),
        permission_mode: root.join(PERMISSION_MODE_FILE),
        provider_profiles: root.join(PROVIDER_PROFILES_FILE),
        model_evidence: root.join(MODEL_EVIDENCE_FILE),
        model_evidence_key: root.join(MODEL_EVIDENCE_KEY_FILE),
        offline_process: root.join(OFFLINE_PROCESS_FILE),
    };
    save_credentials(
        &paths.credentials,
        &mut credentials_with_secret("synthetic-existing"),
    )
    .unwrap();
    fs::write(&paths.model, b"synthetic-settings").unwrap();
    fs::write(&paths.permission_mode, b"synthetic-permission").unwrap();
    let nvidia = paths.nvidia_nim_credentials();
    let (entered, writing) = mpsc::channel();
    let (resume, waiting) = mpsc::channel();
    let (finished, exiting) = mpsc::channel();

    thread::scope(|scope| {
        let dest = &nvidia;
        let model = paths.model.clone();
        let writer = scope.spawn(move || {
            let mut values = CredentialStore::empty();
            values.insert(NVIDIA_NIM_API_KEY, "synthetic-concurrent-nvidia".to_owned());
            save_credentials_using(
                dest,
                &mut values,
                &*credential_vault::default_master_key_store(),
                &PauseBeforeJournal {
                    entered,
                    resume: waiting,
                    model,
                },
                false,
            )
        });
        writing.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!nvidia.exists());
        assert!(!credential_journal_path(&nvidia).exists());

        let paths = &paths;
        let reset = scope.spawn(move || finished.send(remove_settings(paths)).unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        while paths.credentials.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        let shared_reset_complete = !paths.credentials.exists();
        let unrelated_settings_untouched = paths.permission_mode.exists();
        let early = exiting.recv_timeout(Duration::from_millis(500));

        resume.send(()).unwrap();
        writer.join().unwrap().unwrap();
        reset.join().unwrap();
        assert!(
            shared_reset_complete,
            "shared vault reset should finish before waiting on NVIDIA"
        );
        assert!(
            unrelated_settings_untouched,
            "unrelated settings deletion must wait for both vaults"
        );
        assert!(
            matches!(early, Err(RecvTimeoutError::Timeout)),
            "reset finished before the first NVIDIA writer could commit"
        );
        exiting
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert!(!nvidia.exists(), "reset left a usable NVIDIA credential");
        assert!(
            !paths.model.exists(),
            "reset left concurrent NVIDIA model defaults behind"
        );
        assert!(!credential_journal_path(&nvidia).exists());
    });
}

#[test]
fn nvidia_reset_serializes_with_the_complete_provider_settings_commit() {
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::thread;
    use std::time::Duration;

    let directory = TempDir::new();
    let root = directory.path().join("rejentt");
    let paths = UserSettingsPaths {
        model: root.join("config.toml"),
        credentials: root.join(CREDENTIALS_FILE),
        permission_mode: root.join(PERMISSION_MODE_FILE),
        provider_profiles: root.join(PROVIDER_PROFILES_FILE),
        model_evidence: root.join(MODEL_EVIDENCE_FILE),
        model_evidence_key: root.join(MODEL_EVIDENCE_KEY_FILE),
        offline_process: root.join(OFFLINE_PROCESS_FILE),
    };
    let settings = lock_provider_settings(&paths).unwrap();
    let nvidia = paths.nvidia_nim_credentials();
    let mut values = CredentialStore::empty();
    values.insert(
        NVIDIA_NIM_API_KEY,
        "synthetic-paired-settings-key".to_owned(),
    );
    save_credentials(&nvidia, &mut values).unwrap();
    fs::write(&paths.permission_mode, b"synthetic-existing-permissions").unwrap();

    let (entered, entering) = mpsc::channel();
    let (done, finished) = mpsc::channel();
    thread::scope(|scope| {
        let paths = &paths;
        let reset = scope.spawn(move || {
            entered.send(()).unwrap();
            done.send(remove_settings(paths)).unwrap();
        });
        entering.recv_timeout(Duration::from_secs(5)).unwrap();
        let early = finished.recv_timeout(Duration::from_millis(500));
        let settings_unchanged = paths.permission_mode.exists() && nvidia.exists();
        save_model_configuration(
            &paths.model,
            "nvidia_nim",
            "nvidia/test-model",
            super::super::config::RoutingMode::Manual,
            false,
            None,
        )
        .unwrap();
        drop(settings);
        reset.join().unwrap();
        assert!(matches!(early, Err(RecvTimeoutError::Timeout)));
        assert!(
            settings_unchanged,
            "reset modified settings before provider commit"
        );
        finished
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert!(!paths.model.exists());
        assert!(!nvidia.exists());
        assert!(!paths.permission_mode.exists());
    });
}
