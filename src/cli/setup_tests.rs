use super::status::write_status;
use super::*;
#[cfg(target_os = "linux")]
use crate::test_support::{lock_environment, RestoreEnvironmentVariable, TempDir};
use std::fs;

fn settings_paths(directory: &crate::test_support::TempDir) -> UserSettingsPaths {
    let config = directory.path().join("rejentt");
    UserSettingsPaths {
        model: config.join("config.toml"),
        credentials: config.join("credentials.json"),
        permission_mode: config.join("permission-mode"),
        provider_profiles: config.join("provider-profiles.json"),
        model_evidence: config.join("model-evidence.json"),
        model_evidence_key: config.join("model-evidence.key"),
        offline_process: config.join("offline-process.json"),
    }
}

#[cfg(target_os = "linux")]
fn create_offline_process_roots(directory: &TempDir) -> (PathBuf, PathBuf) {
    let toolchain = directory.path().join("toolchain");
    fs::create_dir_all(toolchain.join("bin")).expect("create toolchain bin directory");
    for executable in ["cargo", "rustc"] {
        fs::write(toolchain.join("bin").join(executable), b"\x7fELF")
            .expect("write toolchain identity fixture");
    }
    let registry = directory.path().join("registry");
    fs::create_dir_all(&registry).expect("create registry root");
    (toolchain, registry)
}

#[cfg(target_os = "linux")]
fn tree_snapshot(root: &std::path::Path) -> Vec<(PathBuf, bool, Vec<u8>)> {
    fn collect(
        root: &std::path::Path,
        directory: &std::path::Path,
        snapshot: &mut Vec<(PathBuf, bool, Vec<u8>)>,
    ) {
        for entry in fs::read_dir(directory).expect("read fixture tree") {
            let entry = entry.expect("read fixture entry");
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .expect("fixture path is below root")
                .to_path_buf();
            let file_type = entry.file_type().expect("read fixture file type");
            if file_type.is_dir() {
                snapshot.push((relative, true, Vec::new()));
                collect(root, &path, snapshot);
            } else {
                snapshot.push((relative, false, fs::read(path).expect("read fixture file")));
            }
        }
    }

    let mut snapshot = Vec::new();
    collect(root, root, &mut snapshot);
    snapshot.sort_by(|left, right| left.0.cmp(&right.0));
    snapshot
}

#[test]
fn required_setup_input_distinguishes_eof_invalid_value_and_io() {
    let mut output = Vec::new();
    let cancelled = prompt_required_line(&mut &b""[..], &mut output, "> ").unwrap_err();
    assert!(matches!(cancelled, SetupInputError::Cancelled));
    assert_eq!(
        cancelled.to_string(),
        "setup cancelled; no settings were changed"
    );
    assert!(std::error::Error::source(&cancelled).is_none());

    let invalid = prompt_required_line(&mut &b" \n"[..], &mut output, "> ").unwrap_err();
    assert!(matches!(invalid, SetupInputError::InvalidValue));

    let read = prompt_required_line(&mut &[0xff][..], &mut output, "> ").unwrap_err();
    assert!(matches!(read, SetupInputError::ReadInput(_)));
    assert_eq!(read.to_string(), "could not read interactive input");
    let cause = std::error::Error::source(&read)
        .unwrap()
        .downcast_ref::<io::Error>()
        .unwrap();
    assert_eq!(cause.kind(), io::ErrorKind::InvalidData);
}

#[cfg(target_os = "linux")]
#[test]
fn offline_process_setup_saves_private_roots_without_installing_and_status_reads_them() {
    let _environment_lock = lock_environment();
    let directory = TempDir::new();
    let _restore_config_home = RestoreEnvironmentVariable::set("XDG_CONFIG_HOME", directory.path());
    let (toolchain, registry) = create_offline_process_roots(&directory);
    let toolchain_before = tree_snapshot(&toolchain);
    let registry_before = tree_snapshot(&registry);
    let paths = settings_paths(&directory);

    let arguments = vec![
        OsString::from("--offline-process"),
        OsString::from("--toolchain-root"),
        toolchain.as_os_str().to_owned(),
        OsString::from("--registry-root"),
        registry.as_os_str().to_owned(),
    ];
    let mut input = &b""[..];
    let mut output = Vec::new();
    let mut error = Vec::new();
    assert_eq!(
        run(&arguments, &mut input, &mut output, &mut error).unwrap(),
        0
    );
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("Saved the preprovisioned offline process profile"));
    assert!(output.contains("No toolchain or registry files were installed or downloaded"));
    assert_eq!(tree_snapshot(&toolchain), toolchain_before);
    assert_eq!(tree_snapshot(&registry), registry_before);
    assert!(
        super::super::settings::load_offline_process_configuration(&paths.offline_process)
            .unwrap()
            .is_some()
    );

    let arguments = ["--status", "--json"].map(OsString::from);
    let mut output = Vec::new();
    let mut error = Vec::new();
    assert_eq!(
        run(&arguments, &mut input, &mut output, &mut error).unwrap(),
        0
    );
    let status: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(
        status["offline_process_profile"]["configured"],
        serde_json::Value::Bool(true)
    );
    let expected_settings_path = paths.offline_process.to_string_lossy().into_owned();
    assert_eq!(
        status["offline_process_profile"]["settings_file"].as_str(),
        Some(expected_settings_path.as_str())
    );
    assert_eq!(
        status["offline_process_profile"]["settings_file_must_be_outside_task_workspace"],
        serde_json::Value::Bool(true)
    );
    assert_eq!(
        status["offline_process_profile"]["roots_must_be_disjoint_from_private_settings_directory"],
        serde_json::Value::Bool(true)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn offline_process_setup_rejects_missing_and_invalid_roots_without_writing_settings() {
    let _environment_lock = lock_environment();
    let directory = TempDir::new();
    let _restore_config_home = RestoreEnvironmentVariable::set("XDG_CONFIG_HOME", directory.path());
    let (toolchain, _registry) = create_offline_process_roots(&directory);
    let settings_path = settings_paths(&directory).offline_process;
    let mut input = &b""[..];

    let cases = [
        (
            vec![
                OsString::from("--offline-process"),
                OsString::from("--toolchain-root"),
                toolchain.as_os_str().to_owned(),
            ],
            "needs both --toolchain-root and --registry-root",
        ),
        (
            vec![
                OsString::from("--offline-process"),
                OsString::from("--toolchain-root"),
                toolchain.as_os_str().to_owned(),
                OsString::from("--registry-root"),
                OsString::from("relative/registry"),
            ],
            "toolchain and offline registry roots must be absolute paths",
        ),
        (
            vec![
                OsString::from("--offline-process"),
                OsString::from("--toolchain-root"),
                toolchain.as_os_str().to_owned(),
                OsString::from("--registry-root"),
                directory.path().join("missing-registry").into_os_string(),
            ],
            "cannot resolve offline registry root",
        ),
    ];

    for (arguments, expected_error) in cases {
        let mut output = Vec::new();
        let mut error = Vec::new();
        assert_eq!(
            run(&arguments, &mut input, &mut output, &mut error).unwrap(),
            2
        );
        assert!(String::from_utf8(error).unwrap().contains(expected_error));
        assert!(output.is_empty());
        assert!(!settings_path.exists());
    }
    assert!(!directory.path().join("missing-registry").exists());
}

#[test]
fn legacy_credential_migration_requires_explicit_consent() {
    let directory = crate::test_support::TempDir::new();
    let paths = settings_paths(&directory);
    let secret = "legacy-token-never-print";
    let mut values = std::collections::BTreeMap::new();
    values.insert("OPENAI_API_KEY", secret);
    let legacy = serde_json::to_vec(&values).unwrap();
    super::super::settings::write_private_file(&paths.credentials, &legacy, "credential store")
        .unwrap();

    let mut input = &b"n\n"[..];
    let mut output = Vec::new();
    let mut error = Vec::new();
    assert_eq!(
        configure(&paths, &mut input, &mut output, &mut error).unwrap(),
        0
    );
    assert_eq!(fs::read(&paths.credentials).unwrap(), legacy);
    assert!(String::from_utf8(output)
        .unwrap()
        .contains("Allow migration when these setup settings are saved?"));
}

#[test]
fn approved_legacy_migration_commits_only_after_settings_are_saved() {
    let directory = crate::test_support::TempDir::new();
    let paths = settings_paths(&directory);
    let secret = "legacy-token-never-print";
    let values = std::collections::BTreeMap::from([("OPENAI_API_KEY", secret)]);
    super::super::settings::write_private_file(
        &paths.credentials,
        &serde_json::to_vec(&values).unwrap(),
        "credential store",
    )
    .unwrap();

    let mut input = &b"y\ny\n\n\nllama3.2:1b\ny\n"[..];
    let mut output = Vec::new();
    let mut error = Vec::new();
    assert_eq!(
        configure(&paths, &mut input, &mut output, &mut error).unwrap(),
        0
    );
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("credentials were migrated to encrypted system-vault storage"));
    assert!(!output.contains(secret));
    let serialized = fs::read(&paths.credentials).unwrap();
    assert!(!String::from_utf8_lossy(&serialized).contains(secret));
    assert!(super::super::settings::load_credentials(&paths.credentials)
        .unwrap()
        .unwrap()
        .get("OPENAI_API_KEY")
        .is_some_and(|value| value == secret));
}

#[test]
fn approved_legacy_migration_keeps_plaintext_file_when_setup_is_cancelled() {
    let directory = crate::test_support::TempDir::new();
    let paths = settings_paths(&directory);
    let secret = "legacy-token-never-print";
    let values = std::collections::BTreeMap::from([("OPENAI_API_KEY", secret)]);
    let legacy = serde_json::to_vec(&values).unwrap();
    super::super::settings::write_private_file(&paths.credentials, &legacy, "credential store")
        .unwrap();

    let mut input = &b"y\nn\n"[..];
    let mut output = Vec::new();
    let mut error = Vec::new();
    assert_eq!(
        configure(&paths, &mut input, &mut output, &mut error).unwrap(),
        0
    );
    assert_eq!(fs::read(&paths.credentials).unwrap(), legacy);
    assert!(String::from_utf8(output)
        .unwrap()
        .contains("approved legacy credential file was left in place"));
    assert!(!paths.model.exists());
}

#[test]
fn provider_list_matches_every_supported_cli_provider() {
    for provider in provider_descriptors() {
        assert!(crate::brain::ModelProvider::parse(provider.selector).is_some());
    }
    assert_eq!(
        provider_descriptors()
            .iter()
            .find(|provider| provider.selector == "cloudflare")
            .unwrap()
            .setup_label,
        "Cloudflare Workers AI (direct)"
    );
    assert_eq!(
        provider_descriptors()
            .iter()
            .find(|provider| provider.selector == "cloudflare-ai-gateway")
            .unwrap()
            .setup_label,
        "Cloudflare AI Gateway"
    );
}

#[test]
fn provider_picker_keeps_the_saved_choice_and_accepts_provider_names() {
    let defaults = ModelDefaults {
        model: "gpt-4.1".to_owned(),
        provider: Some("openai".to_owned()),
        routing_mode: RoutingMode::Manual,
        allow_cross_provider_data_transfer: false,
        fallback_budget_micro_usd: None,
        path: PathBuf::from("/user/config/rejentt/config.toml"),
    };
    let mut input = &b"\n"[..];
    let mut output = Vec::new();
    let selected = choose_provider(&mut input, &mut output, Some(&defaults))
        .unwrap()
        .unwrap();
    assert_eq!(selected.selector, "openai");
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("OpenAI — credentials needed (current)"));
    assert!(output.contains("Enter keeps current"));

    let mut input = &b"Google Gemini\n"[..];
    let mut output = Vec::new();
    let selected = choose_provider(&mut input, &mut output, None)
        .unwrap()
        .unwrap();
    assert_eq!(selected.selector, "gemini");
}

#[test]
fn model_picker_keeps_the_saved_model_and_shows_catalog_names_with_ids() {
    let directory = crate::test_support::TempDir::new();
    let paths = settings_paths(&directory);
    let openai = provider_descriptor_by_selector("openai").unwrap();
    let mut input = &b"\n"[..];
    let mut output = Vec::new();
    assert_eq!(
        choose_model(&mut input, &mut output, *openai, &paths, Some("gpt-4.1"))
            .unwrap()
            .as_deref(),
        Some("gpt-4.1")
    );

    let mut input = &b"gpt-4.1-m\n\n"[..];
    let mut output = Vec::new();
    let model = choose_model(&mut input, &mut output, *openai, &paths, None)
        .unwrap()
        .unwrap();
    assert!(model.starts_with("gpt-4"));
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("GPT-4.1 mini (gpt-4.1-mini)"), "{output}");
}

#[test]
fn nvidia_nim_setup_reuses_picker_and_keeps_a_saved_secret_private() {
    let directory = crate::test_support::TempDir::new();
    let paths = settings_paths(&directory);
    let mut input = &b"NVIDIA NIM\nnvidia/nemotron-3-nano-omni-30b-a3b-reasoning\n\n"[..];
    let mut output = Vec::new();
    let provider = choose_provider(&mut input, &mut output, None)
        .unwrap()
        .unwrap();
    assert_eq!(provider.selector, "nvidia_nim");
    let model = choose_model(&mut input, &mut output, provider, &paths, None)
        .unwrap()
        .unwrap();
    assert_eq!(model, "nvidia/nemotron-3-nano-omni-30b-a3b-reasoning");
    assert!(provider
        .auth_fields
        .iter()
        .any(|field| field.name == "NVIDIA_API_KEY" && field.secret));
    let mut credentials = CredentialStore::empty();
    credentials.insert("NVIDIA_API_KEY", "synthetic-nvidia-secret".to_owned());
    collect_credentials(&mut input, &mut output, provider, &mut credentials).unwrap();
    assert_eq!(
        credentials.get("NVIDIA_API_KEY"),
        Some("synthetic-nvidia-secret")
    );
    assert!(!String::from_utf8(output)
        .unwrap()
        .contains("synthetic-nvidia-secret"));
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
}

#[test]
fn credential_prompt_keeps_an_existing_secret_by_default() {
    let provider = provider_descriptor_by_selector("openai").unwrap();
    let field = provider.auth_fields[0];
    let mut credentials = CredentialStore::empty();
    credentials.insert(field.name, "existing-secret-never-print".to_owned());
    let mut input = &b"\n"[..];
    let mut output = Vec::new();
    collect_credentials(&mut input, &mut output, *provider, &mut credentials).unwrap();
    assert!(credentials
        .get(field.name)
        .is_some_and(|value| value == "existing-secret-never-print"));
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("Keep the saved OPENAI_API_KEY credential? [Y/n]"));
    assert!(!output.contains("existing-secret-never-print"));
}

#[test]
fn catalog_search_keeps_gateway_and_workers_ai_models_available() {
    let models = crate::catalog_data::models().unwrap();
    for provider in ["cloudflare", "cloudflare-ai-gateway"] {
        assert!(models
            .iter()
            .any(|model| { crate::catalog_data::provider_matches(provider, &model.provider) }));
    }
}

#[test]
fn catalog_labels_cannot_emit_terminal_control_sequences() {
    assert_eq!(escape_terminal_text("model\u{1b}[31m"), "model\\u{1b}[31m");
}

#[test]
fn parses_bounded_usd_fallback_budgets_to_micro_usd() {
    for (value, expected) in [
        ("1", Some(1_000_000)),
        ("0.25", Some(250_000)),
        ("0.000001", Some(1)),
        ("1000.000000", Some(1_000_000_000)),
        ("0", None),
        ("0.0000001", None),
        ("1000.000001", None),
        ("1e2", None),
        ("-1", None),
    ] {
        assert_eq!(parse_usd_micro(value), expected, "{value}");
    }
}

#[test]
fn setup_status_does_not_render_saved_credential_values() {
    let secret = "must-not-appear-in-status";
    let credentials = {
        let mut credentials = CredentialStore::empty();
        credentials.insert("OPENAI_API_KEY", secret.to_owned());
        credentials
    };
    let paths = UserSettingsPaths {
        model: PathBuf::from("/user/config/rejentt/config.toml"),
        credentials: PathBuf::from("/user/config/rejentt/credentials.json"),
        permission_mode: PathBuf::from("/user/config/rejentt/permission-mode"),
        provider_profiles: PathBuf::from("/user/config/rejentt/provider-profiles.json"),
        model_evidence: PathBuf::from("/user/config/rejentt/model-evidence.json"),
        model_evidence_key: PathBuf::from("/user/config/rejentt/model-evidence.key"),
        offline_process: PathBuf::from("/user/config/rejentt/offline-process.json"),
    };
    let defaults = ModelDefaults {
        model: "test-model".to_owned(),
        provider: Some("openai".to_owned()),
        routing_mode: RoutingMode::Manual,
        allow_cross_provider_data_transfer: false,
        fallback_budget_micro_usd: None,
        path: paths.model.clone(),
    };
    let mut output = Vec::new();
    write_status(
        &mut output,
        Some(&defaults),
        [credentials.len(), 0],
        0,
        &paths,
        false,
    )
    .unwrap();
    let output = String::from_utf8(output).unwrap();
    assert!(!output.contains(secret));
    assert!(output.contains("values hidden"));
}

#[test]
fn setup_review_hides_credential_values() {
    let secret = "review-secret-must-not-appear";
    let mut credentials = CredentialStore::empty();
    credentials.insert("OPENAI_API_KEY", secret.to_owned());
    let paths = UserSettingsPaths {
        model: PathBuf::from("/user/config/rejentt/config.toml"),
        credentials: PathBuf::from("/user/config/rejentt/credentials.json"),
        permission_mode: PathBuf::from("/user/config/rejentt/permission-mode"),
        provider_profiles: PathBuf::from("/user/config/rejentt/provider-profiles.json"),
        model_evidence: PathBuf::from("/user/config/rejentt/model-evidence.json"),
        model_evidence_key: PathBuf::from("/user/config/rejentt/model-evidence.key"),
        offline_process: PathBuf::from("/user/config/rejentt/offline-process.json"),
    };
    let provider = provider_descriptors()
        .iter()
        .find(|provider| provider.selector == "openai")
        .unwrap();
    let mut output = Vec::new();
    write_review(&mut output, &paths, *provider, "gpt-4.1", 1, 0, false).unwrap();
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("OpenAI"));
    assert!(output.contains("gpt-4.1"));
    assert!(output.contains("values hidden"));
    assert!(!output.contains(secret));
}

#[test]
fn setup_status_preserves_writer_errors() {
    struct ClosedOutput;

    impl Write for ClosedOutput {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "status output closed",
            ))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let directory = crate::test_support::TempDir::new();
    let paths = settings_paths(&directory);
    let error = write_status(&mut ClosedOutput, None, [0, 0], 0, &paths, false).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert_eq!(error.to_string(), "status output closed");
}

#[test]
fn nvidia_builtin_setup_preserves_the_original_encrypted_credential_generation() {
    let directory = crate::test_support::TempDir::new();
    let paths = settings_paths(&directory);
    let mut existing = CredentialStore::empty();
    existing.insert("OPENAI_API_KEY", "synthetic-existing-openai-key".to_owned());
    save_credentials(&paths.credentials, &mut existing).unwrap();
    let before = fs::read(&paths.credentials).unwrap();

    // Reuse a preconfigured NVIDIA key to drive the real setup routine without a
    // real terminal's masked prompt or any network request.
    let mut settings = CredentialStore::empty();
    settings.insert(NVIDIA_NIM_API_KEY, "synthetic-nvidia-key".to_owned());
    let isolated = paths.nvidia_nim_credentials();
    save_credentials(&isolated, &mut settings).unwrap();

    let mut input = &b"y\nNVIDIA NIM\nnvidia/nemotron-3-nano-omni-30b-a3b-reasoning\n\ny\nn\n"[..];
    let mut output = Vec::new();
    let mut error = Vec::new();
    assert_eq!(
        configure(&paths, &mut input, &mut output, &mut error).unwrap(),
        0
    );
    let output_text = String::from_utf8_lossy(&output);
    assert!(output_text.contains("Saved NVIDIA NIM"));
    assert!(output_text.contains(&format!(
        "Encrypted NVIDIA NIM credential file: {}",
        isolated.display()
    )));
    assert!(!String::from_utf8_lossy(&output).contains("synthetic-nvidia-key"));
    // Old binaries must be able to read their original bytes while the new
    // provider remains configured.
    assert!(
        fs::read(&paths.credentials).unwrap() == before,
        "NVIDIA NIM setup changed the shared credential generation"
    );
    assert!(load_credentials(&paths.credentials)
        .unwrap()
        .unwrap()
        .get(NVIDIA_NIM_API_KEY)
        .is_none());
    let saved = load_credentials(&isolated).unwrap().unwrap();
    assert!(saved.get(NVIDIA_NIM_API_KEY) == Some("synthetic-nvidia-key"));
    assert_eq!(saved.len(), 1);
    assert!(
        !String::from_utf8_lossy(&fs::read(&isolated).unwrap()).contains("synthetic-nvidia-key")
    );
    let mut status = Vec::new();
    write_status(&mut status, None, [0, 1], 0, &paths, false).unwrap();
    let status = String::from_utf8(status).unwrap();
    assert!(status.contains("Encrypted NVIDIA NIM credential file:"));
    assert!(!status.contains("Encrypted credential file:"));
    assert!(!status.contains("synthetic-nvidia-key"));
    super::super::settings::remove_settings(&paths).unwrap();
    assert!(!isolated.exists());
    assert!(!paths.credentials.exists());
}

#[test]
fn nvidia_unreadable_store_does_not_hide_unrelated_setup_status() {
    use crate::test_support::{lock_environment, RestoreEnvironmentVariable, TempDir};
    let _environment_lock = lock_environment();
    let directory = TempDir::new();
    let _config_home = RestoreEnvironmentVariable::set("XDG_CONFIG_HOME", directory.path());
    let _openai_env = RestoreEnvironmentVariable::remove("OPENAI_API_KEY");
    let paths = user_settings_paths().unwrap();
    let mut existing = CredentialStore::empty();
    existing.insert(
        "OPENAI_API_KEY",
        "synthetic-openai-status-do-not-print".to_owned(),
    );
    save_credentials(&paths.credentials, &mut existing).unwrap();
    save_model_configuration(
        &paths.model,
        "openai",
        "gpt-4.1",
        RoutingMode::Manual,
        false,
        None,
    )
    .unwrap();
    fs::create_dir_all(paths.nvidia_nim_credentials()).unwrap();
    let mut output = Vec::new();
    assert_eq!(show_status(&mut output, true).unwrap(), 0);
    assert!(!String::from_utf8_lossy(&output).contains("synthetic-openai-status"));
    let status: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(status["provider"], "openai");
    assert_eq!(status["credential_count"], 1);
    assert_eq!(status["nvidia_nim_credentials"], "unavailable");
    assert_eq!(status["provider_readiness"]["configured"], true);
}

#[test]
fn nvidia_setup_refuses_to_restore_defaults_after_reset_at_confirmation() {
    assert_nvidia_setup_rejects_reset_at_confirmation(true, false);
}

#[test]
fn nvidia_setup_refuses_to_save_after_reset_without_model_defaults() {
    assert_nvidia_setup_rejects_reset_at_confirmation(false, false);
}

#[test]
fn nvidia_setup_refuses_to_migrate_legacy_credentials_removed_by_reset() {
    assert_nvidia_setup_rejects_reset_at_confirmation(false, true);
}

fn assert_nvidia_setup_rejects_reset_at_confirmation(
    has_model_defaults: bool,
    legacy_shared_store: bool,
) {
    use std::io::Cursor;

    struct ResetAtConfirmation<'a> {
        prefix: Cursor<&'a [u8]>,
        confirm: Cursor<&'a [u8]>,
        paths: &'a UserSettingsPaths,
        reset: bool,
    }

    impl Read for ResetAtConfirmation<'_> {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            let count = self.prefix.read(bytes)?;
            if count != 0 {
                return Ok(count);
            }
            if !self.reset {
                super::super::settings::remove_settings(self.paths).unwrap();
                self.reset = true;
            }
            self.confirm.read(bytes)
        }
    }

    let directory = crate::test_support::TempDir::new();
    let paths = settings_paths(&directory);
    if legacy_shared_store {
        super::super::settings::write_private_file(
            &paths.credentials,
            br#"{"OPENAI_API_KEY":"synthetic-existing-key"}"#,
            "credential store",
        )
        .unwrap();
    } else {
        let mut existing = CredentialStore::empty();
        existing.insert("OPENAI_API_KEY", "synthetic-existing-key".to_owned());
        save_credentials(&paths.credentials, &mut existing).unwrap();
    }
    if has_model_defaults {
        save_model_configuration(
            &paths.model,
            "openai",
            "gpt-4.1",
            RoutingMode::Automatic,
            true,
            Some(1_000_000),
        )
        .unwrap();
    }
    let prefix: &[u8] = if legacy_shared_store {
        b"y\ny\nNVIDIA NIM\nnvidia/nemotron-3-nano-omni-30b-a3b-reasoning\n"
    } else {
        b"y\nNVIDIA NIM\nnvidia/nemotron-3-nano-omni-30b-a3b-reasoning\n"
    };
    let mut input = ResetAtConfirmation {
        prefix: Cursor::new(prefix),
        confirm: Cursor::new(&b"y\nn\n"[..]),
        paths: &paths,
        reset: false,
    };
    let mut output = Vec::new();
    let mut error = Vec::new();
    let result = configure_with_credentials(
        &paths,
        &mut input,
        &mut output,
        &mut error,
        |_, _, _, credentials| {
            assert!(credentials.is_empty());
            credentials.insert(NVIDIA_NIM_API_KEY, "synthetic-first-nvidia".to_owned());
            Ok(())
        },
    )
    .unwrap();
    assert!(input.reset);
    assert_eq!(result, 2);
    assert!(String::from_utf8_lossy(&error).contains("changed during setup"));
    assert!(!paths.model.exists());
    assert!(!paths.credentials.exists());
    assert!(!paths.nvidia_nim_credentials().exists());
}
