use super::super::config::{
    load_model_defaults, validate_route_settings, RoutingMode, MAX_FALLBACK_BUDGET_MICRO_USD,
};
use super::super::help::usage_error;
use super::super::settings::{
    lock_provider_settings, remove_settings, save_model_configuration,
    save_offline_process_configuration, save_permission_mode, user_settings_paths,
    UserSettingsPaths,
};
use super::{has_config_override, prompt_yes_no};
use crate::tools::permission_policy::PermissionMode;
use std::ffi::OsString;
use std::io::{self, Read, Write};

pub(super) fn set_offline_process_configuration(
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

pub(super) fn set_permission_mode(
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

pub(super) fn set_routing_mode(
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
    let settings_lock = match lock_provider_settings(&paths) {
        Ok(lock) => lock,
        Err(message) => return usage_error(error, Some("setup"), &message.to_string()),
    };
    let defaults = match load_model_defaults(&paths.model).map_err(|cause| cause.to_string()) {
        Ok(Some(defaults)) => defaults,
        Ok(None) => {
            return usage_error(
                error,
                Some("setup"),
                "run `rejentt setup` first to save a provider and model",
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
    drop(settings_lock);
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
            "REJENTT_CONFIG is set and may override this mode for task runs."
        )?;
    }
    Ok(0)
}

pub(super) fn parse_usd_micro(value: &str) -> Option<u64> {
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
pub(super) enum SetupMode {
    Configure,
    Status,
    Reset,
}

pub(super) fn reset_settings(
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
