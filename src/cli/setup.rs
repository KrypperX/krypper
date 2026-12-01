//! Interactive, per-user model and provider configuration.

mod input;
mod status;

#[cfg(test)]
use super::config::ModelDefaults;
#[cfg(test)]
use crate::brain::{provider_descriptor_by_selector, provider_descriptors};
use input::{choose_model, choose_provider, collect_credentials, prompt_yes_no, provider_label};
#[cfg(test)]
use input::{escape_terminal_text, prompt_required_line, SetupInputError};
use status::show_status;

use super::config::{
    load_model_defaults, validate_route_settings, RoutingMode, MAX_FALLBACK_BUDGET_MICRO_USD,
};
use super::help::{usage_error, write_setup_help};
use super::settings::{
    load_credentials, load_legacy_credentials, remove_settings, save_credentials,
    save_credentials_after_approved_migration, save_model_configuration,
    save_offline_process_configuration, save_permission_mode, user_settings_paths, CredentialStore,
    CredentialStoreError, UserSettingsPaths,
};
use super::setup_probe::test_connection;
use crate::brain::ProviderDescriptor;
use crate::tools::permission_policy::PermissionMode;
use std::ffi::OsString;
use std::io::{self, IsTerminal, Read, Write};
#[cfg(test)]
use std::path::PathBuf;

pub(super) fn run(
    arguments: &[OsString],
    input: &mut dyn Read,
    output: &mut dyn Write,
    error: &mut dyn Write,
) -> io::Result<i32> {
    if arguments
        .iter()
        .any(|argument| argument == "-h" || argument == "--help")
    {
        write_setup_help(output)?;
        return Ok(0);
    }

    if arguments
        .iter()
        .any(|argument| argument == "--routing-mode")
    {
        return set_routing_mode(arguments, output, error);
    }

    if arguments
        .iter()
        .any(|argument| argument == "--permission-mode")
    {
        return set_permission_mode(arguments, output, error);
    }

    if arguments
        .iter()
        .any(|argument| argument == "--offline-process")
    {
        return set_offline_process_configuration(arguments, output, error);
    }

    let (mode, status_json) = match arguments {
        [] => (SetupMode::Configure, false),
        [argument] if argument == "--status" => (SetupMode::Status, false),
        [status, json] if status == "--status" && json == "--json" => (SetupMode::Status, true),
        [argument] if argument == "--reset" => (SetupMode::Reset, false),
        _ => return usage_error(error, Some("setup"), "unrecognized or duplicate option"),
    };

    if mode == SetupMode::Status {
        return show_status(output, status_json);
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return usage_error(
            error,
            Some("setup"),
            "setup requires an interactive terminal; set provider environment variables to configure non-interactive runs",
        );
    }

    let paths = match user_settings_paths() {
        Some(paths) => paths,
        None => {
            return usage_error(
                error,
                Some("setup"),
                "cannot find a user configuration directory; set XDG_CONFIG_HOME or HOME",
            )
        }
    };

    if mode == SetupMode::Reset {
        return reset_settings(&paths, input, output, error);
    }
    configure(&paths, input, output, error)
}

fn set_offline_process_configuration(
    arguments: &[OsString],
    output: &mut dyn Write,
    error: &mut dyn Write,
) -> io::Result<i32> {
    if arguments
        .first()
        .is_none_or(|argument| argument != "--offline-process")
    {
        return usage_error(
            error,
            Some("setup"),
            "use --offline-process --toolchain-root PATH --registry-root PATH",
        );
    }
    if !cfg!(target_os = "linux") {
        return usage_error(
            error,
            Some("setup"),
            "the offline process profile is currently available only on Linux",
        );
    }
    let mut toolchain_root = None;
    let mut registry_root = None;
    let mut index = 1;
    while index < arguments.len() {
        let Some(option) = arguments[index].to_str() else {
            return usage_error(
                error,
                Some("setup"),
                "offline process options must be valid UTF-8",
            );
        };
        let slot = match option {
            "--toolchain-root" if toolchain_root.is_none() => &mut toolchain_root,
            "--registry-root" if registry_root.is_none() => &mut registry_root,
            _ => {
                return usage_error(
                    error,
                    Some("setup"),
                    "use --offline-process --toolchain-root PATH --registry-root PATH without duplicate options",
                )
            }
        };
        index += 1;
        let Some(value) = arguments.get(index) else {
            return usage_error(
                error,
                Some("setup"),
                "offline process root path is required",
            );
        };
        if value.to_str().is_none() {
            return usage_error(
                error,
                Some("setup"),
                "offline process root paths must be valid UTF-8",
            );
        }
        *slot = Some(std::path::PathBuf::from(value));
        index += 1;
    }
    let (Some(toolchain_root), Some(registry_root)) = (toolchain_root, registry_root) else {
        return usage_error(
            error,
            Some("setup"),
            "--offline-process needs both --toolchain-root and --registry-root",
        );
    };
    let Some(paths) = user_settings_paths() else {
        return usage_error(
            error,
            Some("setup"),
            "cannot find a user configuration directory; set XDG_CONFIG_HOME or HOME",
        );
    };
    if let Err(message) =
        save_offline_process_configuration(&paths.offline_process, &toolchain_root, &registry_root)
    {
        return usage_error(error, Some("setup"), &message.to_string());
    }
    writeln!(
        output,
        "Saved the preprovisioned offline process profile for this user."
    )?;
    writeln!(
        output,
        "No toolchain or registry files were installed or downloaded."
    )?;
    Ok(0)
}

fn set_permission_mode(
    arguments: &[OsString],
    output: &mut dyn Write,
    error: &mut dyn Write,
) -> io::Result<i32> {
    if arguments.len() != 2 || arguments[0] != "--permission-mode" {
        return usage_error(
            error,
            Some("setup"),
            "use --permission-mode ask|risk-based|full-access",
        );
    }
    let Some(value) = arguments[1].to_str() else {
        return usage_error(error, Some("setup"), "permission mode must be valid UTF-8");
    };
    let mode = match PermissionMode::parse(value) {
        Ok(mode) => mode,
        Err(message) => return usage_error(error, Some("setup"), message),
    };
    let Some(paths) = user_settings_paths() else {
        return usage_error(
            error,
            Some("setup"),
            "cannot find a user configuration directory; set XDG_CONFIG_HOME or HOME",
        );
    };
    if let Err(cause) = save_permission_mode(&paths.permission_mode, mode) {
        return usage_error(error, Some("setup"), &cause.to_string());
    }
    writeln!(
        output,
        "Saved {} permission mode for this user.",
        mode.as_str()
    )?;
    if mode == PermissionMode::FullAccess {
        writeln!(
            output,
            "This is only a per-user preference. Each Linux task still needs an explicit controlling-terminal confirmation before its provider starts."
        )?;
    }
    Ok(0)
}

fn set_routing_mode(
    arguments: &[OsString],
    output: &mut dyn Write,
    error: &mut dyn Write,
) -> io::Result<i32> {
    let mut selected_mode = None;
    let mut allow_cross_provider_data_transfer = false;
    let mut fallback_budget_micro_usd = None;
    let mut index = 0;
    while index < arguments.len() {
        let Some(option) = arguments[index].to_str() else {
            return usage_error(error, Some("setup"), "arguments must be valid UTF-8");
        };
        match option {
            "--routing-mode" if selected_mode.is_none() => {
                index += 1;
                let Some(value) = arguments.get(index).and_then(|value| value.to_str()) else {
                    return usage_error(
                        error,
                        Some("setup"),
                        "--routing-mode needs manual or automatic",
                    );
                };
                selected_mode = match value {
                    "manual" => Some(RoutingMode::Manual),
                    "automatic" | "auto" => Some(RoutingMode::Automatic),
                    _ => {
                        return usage_error(
                            error,
                            Some("setup"),
                            "routing mode must be manual or automatic",
                        )
                    }
                };
            }
            "--allow-cross-provider" if !allow_cross_provider_data_transfer => {
                allow_cross_provider_data_transfer = true;
            }
            "--fallback-budget-usd" if fallback_budget_micro_usd.is_none() => {
                index += 1;
                let Some(value) = arguments.get(index).and_then(|value| value.to_str()) else {
                    return usage_error(
                        error,
                        Some("setup"),
                        "--fallback-budget-usd needs a positive USD amount",
                    );
                };
                fallback_budget_micro_usd = match parse_usd_micro(value) {
                    Some(value) => Some(value),
                    None => return usage_error(error, Some("setup"), "fallback budget must be a positive amount with at most six decimal places and no more than $1000"),
                };
            }
            _ => {
                return usage_error(
                    error,
                    Some("setup"),
                    "unrecognized or duplicate routing option",
                )
            }
        }
        index += 1;
    }
    let Some(routing_mode) = selected_mode else {
        return usage_error(error, Some("setup"), "--routing-mode is required");
    };
    if let Err(message) = validate_route_settings(
        routing_mode,
        allow_cross_provider_data_transfer,
        fallback_budget_micro_usd,
    ) {
        return usage_error(error, Some("setup"), message);
    }
    let Some(paths) = user_settings_paths() else {
        return usage_error(
            error,
            Some("setup"),
            "cannot find a user configuration directory; set XDG_CONFIG_HOME or HOME",
        );
    };
    let defaults = match load_model_defaults(&paths.model).map_err(|cause| cause.to_string()) {
        Ok(Some(defaults)) => defaults,
        Ok(None) => {
            return usage_error(
                error,
                Some("setup"),
                "run `krypper setup` first to save a provider and model",
            )
        }
        Err(message) => return usage_error(error, Some("setup"), &message),
    };
    let provider = defaults.provider.as_deref().unwrap_or("ollama");
    if let Err(message) = save_model_configuration(
        &paths.model,
        provider,
        &defaults.model,
        routing_mode,
        allow_cross_provider_data_transfer,
        fallback_budget_micro_usd,
    ) {
        return usage_error(error, Some("setup"), &message.to_string());
    }
    let mode_name = routing_mode.as_str();
    writeln!(output, "Saved {mode_name} routing for this user.")?;
    if routing_mode == RoutingMode::Automatic {
        writeln!(
            output,
            "Cross-provider task data transfer: {}",
            if allow_cross_provider_data_transfer {
                "allowed"
            } else {
                "blocked"
            }
        )?;
        match fallback_budget_micro_usd {
            Some(budget) => writeln!(
                output,
                "Bounded fallback: enabled with a ${:.6} aggregate estimate ceiling.",
                budget as f64 / 1_000_000.0
            )?,
            None => writeln!(
                output,
                "Bounded fallback: disabled; use --fallback-budget-usd USD to opt in."
            )?,
        }
    }
    if has_config_override() {
        writeln!(
            output,
            "KRYPPER_CONFIG is set and may override this mode for task runs."
        )?;
    }
    Ok(0)
}

fn parse_usd_micro(value: &str) -> Option<u64> {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if whole.is_empty()
        || !whole.bytes().all(|byte| byte.is_ascii_digit())
        || fraction.len() > 6
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let whole = whole.parse::<u64>().ok()?;
    let fractional = if fraction.is_empty() {
        0
    } else {
        fraction.parse::<u64>().ok()? * 10_u64.checked_pow((6 - fraction.len()) as u32)?
    };
    let total = whole.checked_mul(1_000_000)?.checked_add(fractional)?;
    (total > 0 && total <= MAX_FALLBACK_BUDGET_MICRO_USD).then_some(total)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SetupMode {
    Configure,
    Status,
    Reset,
}

fn reset_settings(
    paths: &UserSettingsPaths,
    input: &mut dyn Read,
    output: &mut dyn Write,
    error: &mut dyn Write,
) -> io::Result<i32> {
    if !prompt_yes_no(
        input,
        output,
        "Remove saved defaults, permission mode, provider profiles, stored credentials, and local provider evidence from this user account? [y/N] ",
        false,
    )? {
        writeln!(output, "No settings removed.")?;
        return Ok(0);
    }
    match remove_settings(paths) {
        Ok(()) => {
            writeln!(
                output,
                "Per-user provider settings and runtime evidence removed."
            )?;
            Ok(0)
        }
        Err(message) => usage_error(error, Some("setup"), &message.to_string()),
    }
}

fn configure(
    paths: &UserSettingsPaths,
    input: &mut dyn Read,
    output: &mut dyn Write,
    error: &mut dyn Write,
) -> io::Result<i32> {
    let mut migration_approved = false;
    let existing_defaults =
        match load_model_defaults(&paths.model).map_err(|cause| cause.to_string()) {
            Ok(defaults) => defaults,
            Err(message) => return usage_error(error, Some("setup"), &message),
        };
    let mut credentials = match load_credentials(&paths.credentials) {
        Ok(Some(credentials)) => credentials,
        Ok(None) => CredentialStore::empty(),
        Err(CredentialStoreError::LegacyPlaintext(_)) => {
            writeln!(
                output,
                "The existing credential file contains plaintext values. Saving setup will store them in the system credential vault and replace the active file."
            )?;
            if !prompt_yes_no(
                input,
                output,
                "Allow migration when these setup settings are saved? [y/N] ",
                false,
            )? {
                writeln!(output, "No settings changed.")?;
                return Ok(0);
            }
            migration_approved = true;
            match load_legacy_credentials(&paths.credentials) {
                Ok(credentials) => credentials,
                Err(message) => return usage_error(error, Some("setup"), &message.to_string()),
            }
        }
        Err(message) => return usage_error(error, Some("setup"), &message.to_string()),
    };
    if existing_defaults.is_some() || !credentials.is_empty() {
        writeln!(
            output,
            "Existing settings found. Continuing replaces the provider/model defaults and updates the selected provider's credentials; credentials for other providers are kept."
        )?;
        if !prompt_yes_no(input, output, "Continue? [y/N] ", false)? {
            if migration_approved {
                writeln!(
                    output,
                    "No model settings saved; the approved legacy credential file was left in place."
                )?;
            } else {
                writeln!(output, "No settings changed.")?;
            }
            return Ok(0);
        }
    }

    let Some(provider) = choose_provider(input, output, existing_defaults.as_ref())? else {
        write_cancelled_setup(output, migration_approved)?;
        return Ok(0);
    };
    let current_model = existing_defaults
        .as_ref()
        .filter(|defaults| {
            defaults
                .provider
                .as_deref()
                .unwrap_or("ollama")
                .eq_ignore_ascii_case(provider.selector)
        })
        .map(|defaults| defaults.model.as_str());
    let Some(model) = choose_model(input, output, provider, paths, current_model)? else {
        write_cancelled_setup(output, migration_approved)?;
        return Ok(0);
    };
    if let Err(message) = collect_credentials(input, output, provider, &mut credentials) {
        return usage_error(error, Some("setup"), &message.to_string());
    }

    let selected_credential_count = provider
        .auth_fields
        .iter()
        .filter(|field| credentials.get(field.name).is_some())
        .count();
    let retained_credential_count = credentials.len().saturating_sub(selected_credential_count);
    write_review(
        output,
        paths,
        provider,
        &model,
        selected_credential_count,
        retained_credential_count,
    )?;
    if !prompt_yes_no(
        input,
        output,
        "Save these settings for this user? [y/N] ",
        false,
    )? {
        write_cancelled_setup(output, migration_approved)?;
        return Ok(0);
    }

    let save_result = if migration_approved {
        save_credentials_after_approved_migration(&paths.credentials, &mut credentials)
    } else {
        save_credentials(&paths.credentials, &mut credentials)
    };
    if let Err(message) = save_result {
        return usage_error(error, Some("setup"), &message.to_string());
    }
    let routing = existing_defaults.as_ref();
    if let Err(message) = save_model_configuration(
        &paths.model,
        provider.selector,
        &model,
        routing.map_or(RoutingMode::Manual, |value| value.routing_mode),
        routing.is_some_and(|value| value.allow_cross_provider_data_transfer),
        routing.and_then(|value| value.fallback_budget_micro_usd),
    ) {
        return usage_error(error, Some("setup"), &message.to_string());
    }
    if migration_approved {
        writeln!(
            output,
            "The approved legacy credentials were migrated to encrypted system-vault storage."
        )?;
    }
    writeln!(
        output,
        "Saved {} with model `{model}` for this user.\nModel defaults: {}",
        provider.setup_label,
        paths.model.display()
    )?;
    if !provider.auth_fields.is_empty() {
        writeln!(
            output,
            "Credentials are encrypted with a key stored in the system credential vault."
        )?;
        writeln!(
            output,
            "Environment variables override saved values; unset an existing variable to use the saved value."
        )?;
    } else {
        writeln!(output, "Ollama does not need an API credential.")?;
    }
    if has_config_override() {
        writeln!(
            output,
            "KRYPPER_CONFIG is set and overrides these saved model defaults for task runs."
        )?;
    }

    let test_prompt = if provider.selector == "ollama" {
        "Send one short request to the local Ollama instance to test it? [y/N] "
    } else {
        "Send one short request to test this provider? It sends a prompt to the selected service and may incur charges. [y/N] "
    };
    if prompt_yes_no(input, output, test_prompt, false)? {
        test_connection(provider, &model, paths, &credentials, output)?;
    }
    Ok(0)
}

fn write_cancelled_setup(output: &mut dyn Write, migration_approved: bool) -> io::Result<()> {
    if migration_approved {
        writeln!(
            output,
            "Setup cancelled; no settings saved and the approved legacy credential file was left in place."
        )
    } else {
        writeln!(output, "Setup cancelled; no settings changed.")
    }
}

fn write_review(
    output: &mut dyn Write,
    paths: &UserSettingsPaths,
    provider: ProviderDescriptor,
    model: &str,
    selected_credential_count: usize,
    retained_credential_count: usize,
) -> io::Result<()> {
    writeln!(output, "\nReview your setup:")?;
    writeln!(output, "  Provider: {}", provider.setup_label)?;
    writeln!(output, "  Model: {model}")?;
    if selected_credential_count == 0 {
        writeln!(output, "  Credentials: none required for this provider")?;
    } else {
        writeln!(
            output,
            "  Credentials for this provider: {selected_credential_count} field(s); values hidden"
        )?;
    }
    if retained_credential_count > 0 {
        writeln!(
            output,
            "  Other saved credentials kept: {retained_credential_count} field(s); values hidden"
        )?;
    }
    if selected_credential_count + retained_credential_count > 0 {
        writeln!(
            output,
            "  Encrypted credential file: {}",
            paths.credentials.display()
        )?;
        writeln!(
            output,
            "  A key stored in the system credential vault protects the credential values."
        )?;
    }
    writeln!(output, "  Model defaults: {}", paths.model.display())?;
    Ok(())
}

fn has_config_override() -> bool {
    std::env::var_os("KRYPPER_CONFIG").is_some_and(|value| !value.as_os_str().is_empty())
}

#[cfg(test)]
#[path = "setup_tests.rs"]
mod tests;
