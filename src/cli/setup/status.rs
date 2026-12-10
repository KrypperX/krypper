use super::super::config::{ModelDefaults, RoutingMode};
use super::super::model_catalog::{cache_path_for_user_settings, load_catalog, CatalogOrigin};
use super::super::model_routing::{ModelRoutingError, ModelRoutingService};
use super::super::provider_profiles::load_provider_profiles;
#[cfg(target_os = "linux")]
use super::super::settings::load_offline_process_configuration;
use super::super::settings::{
    load_credentials, load_permission_mode, user_settings_paths, UserSettingsPaths,
};
use super::{has_config_override, provider_label};
use std::io::{self, Write};

pub(super) fn show_status(output: &mut dyn Write, json: bool) -> io::Result<i32> {
    let paths = match user_settings_paths() {
        Some(paths) => paths,
        None => {
            writeln!(output, "No per-user configuration directory is available.")?;
            writeln!(output, "Permission mode: ask (default)")?;
            writeln!(
                output,
                "Full Access: Linux only; each task requires terminal confirmation"
            )?;
            return Ok(0);
        }
    };
    let model_routing = ModelRoutingService::for_user_settings(&paths);
    let defaults = match model_routing.load_user_defaults() {
        Ok(defaults) => defaults,
        Err(message) => {
            writeln!(output, "krypper setup: {message}")?;
            return Ok(2);
        }
    };
    let credentials = match load_credentials(&paths.credentials) {
        Ok(credentials) => credentials,
        Err(message) => {
            writeln!(output, "krypper setup: {message}")?;
            return Ok(2);
        }
    };
    let isolated = load_credentials(&paths.nvidia_nim_credentials());
    let isolated_unavailable = isolated.is_err();
    let shared_count = credentials.as_ref().map_or(0, |store| store.len());
    let isolated_count = isolated
        .ok()
        .flatten()
        .as_ref()
        .map_or(0, |store| store.len());
    let permission_mode = match load_permission_mode(&paths.permission_mode) {
        Ok(mode) => mode,
        Err(cause) => {
            writeln!(output, "krypper setup: {cause}")?;
            return Ok(2);
        }
    };
    let profile_count = match load_provider_profiles(&paths.provider_profiles) {
        Ok(profiles) => profiles.len(),
        Err(message) => {
            writeln!(output, "krypper setup: {message}")?;
            return Ok(2);
        }
    };
    #[cfg(target_os = "linux")]
    let offline_process_configured =
        match load_offline_process_configuration(&paths.offline_process) {
            Ok(configuration) => configuration.is_some(),
            Err(message) => {
                writeln!(output, "krypper setup: {message}")?;
                return Ok(2);
            }
        };
    #[cfg(not(target_os = "linux"))]
    let offline_process_configured = false;

    let readiness = match defaults.as_ref() {
        Some(defaults) => match model_routing.provider_readiness_for_default(defaults) {
            Ok(readiness) => readiness,
            Err(message) => {
                writeln!(output, "krypper setup: {message}")?;
                return Ok(2);
            }
        },
        None => None,
    };
    let catalog = match load_catalog(Some(&cache_path_for_user_settings(&paths.model))) {
        Ok(catalog) => catalog,
        Err(message) => {
            writeln!(output, "krypper setup: {message}")?;
            return Ok(2);
        }
    };
    let route: Option<Result<crate::routing::RoutingSelection, ModelRoutingError>> = defaults
        .as_ref()
        .map(|defaults| model_routing.configured_route(defaults));

    if json {
        let route_value = route.as_ref().map(|route| match route {
            Ok(route) => serde_json::json!({
                "provider": route.provider,
                "model": route.model,
                "reason": route.reason.as_str(),
            }),
            Err(message) => serde_json::json!({ "error": message.to_string() }),
        });
        let mut value = serde_json::json!({
            "provider": defaults.as_ref().and_then(|value| value.provider.as_deref()).unwrap_or("ollama"),
            "model": defaults.as_ref().map(|value| value.model.as_str()),
            "routing_mode": defaults.as_ref().map(|value| value.routing_mode.as_str()),
            "allow_cross_provider_data_transfer": defaults.as_ref().is_some_and(|value| value.allow_cross_provider_data_transfer),
            "fallback_budget_micro_usd": defaults.as_ref().and_then(|value| value.fallback_budget_micro_usd),
            "provider_readiness": readiness,
            "route": route_value,
            "catalog": {
                "origin": match catalog.origin { CatalogOrigin::Embedded => "embedded", CatalogOrigin::RefreshedCache => "refreshed_cache" },
                "stale": catalog.stale,
                "provenance": catalog.view.provenance,
            },
            "credential_count": shared_count + isolated_count,
            "provider_profile_count": profile_count,
            "permission_mode": permission_mode.as_str(),
            "offline_process_profile": {
                "configured": offline_process_configured,
                "available": cfg!(target_os = "linux"),
                "settings_file": paths.offline_process,
                "roots_must_be_disjoint_from_private_settings_directory": true,
                "settings_file_must_be_outside_task_workspace": true,
            },
            "full_access_available": cfg!(target_os = "linux"),
            "full_access_task_confirmation_required": true,
            "config_override": has_config_override(),
        });
        if isolated_unavailable {
            value["nvidia_nim_credentials"] = serde_json::json!("unavailable");
        }
        serde_json::to_writer_pretty(&mut *output, &value)?;
        writeln!(output)?;
        return Ok(0);
    }

    write_status(
        output,
        defaults.as_ref(),
        [shared_count, isolated_count],
        profile_count,
        &paths,
        has_config_override(),
    )?;
    if isolated_unavailable {
        writeln!(output, "Saved NVIDIA NIM credentials: unavailable")?;
    }
    writeln!(output, "Permission mode: {}", permission_mode.as_str())?;
    writeln!(
        output,
        "Offline process profile: {}",
        if cfg!(target_os = "linux") {
            if offline_process_configured {
                "configured"
            } else {
                "not configured"
            }
        } else {
            "unavailable on this platform"
        }
    )?;
    writeln!(
        output,
        "Offline profile roots must be disjoint from each other and the private settings directory; each task also requires disjoint roots and the settings file outside its workspace."
    )?;
    writeln!(
        output,
        "Full Access: Linux direct-argv host process; per-task terminal confirmation required"
    )?;
    match readiness {
        Some(readiness) => writeln!(
            output,
            "Provider readiness: discoverable={} executable={} configured={} verification={:?}",
            readiness.discoverable,
            readiness.executable,
            readiness.configured,
            readiness.verification
        )?,
        None => writeln!(
            output,
            "Provider readiness: unknown (no saved built-in provider/model)"
        )?,
    }
    match route {
        Some(Ok(route)) => writeln!(
            output,
            "Selected route: {}/{} ({})",
            route.provider.as_deref().unwrap_or("unknown"),
            route.model,
            route.reason.as_str()
        )?,
        Some(Err(message)) => writeln!(output, "Selected route: unavailable ({message})")?,
        None => writeln!(output, "Selected route: not configured")?,
    }
    writeln!(
        output,
        "Catalog: {}{} ({} source(s))",
        match catalog.origin {
            CatalogOrigin::Embedded => "embedded",
            CatalogOrigin::RefreshedCache => "refreshed cache",
        },
        if catalog.stale { "; stale" } else { "" },
        catalog.view.provenance.len()
    )?;
    Ok(0)
}

pub(super) fn write_status(
    output: &mut dyn Write,
    defaults: Option<&ModelDefaults>,
    [shared_count, isolated_count]: [usize; 2],
    profile_count: usize,
    paths: &UserSettingsPaths,
    config_override: bool,
) -> io::Result<()> {
    match defaults {
        Some(defaults) => {
            let provider = defaults.provider.as_deref().unwrap_or("ollama");
            writeln!(
                output,
                "Provider: {} ({provider})\nModel: {}\nDefaults file: {}",
                provider_label(provider),
                defaults.model,
                paths.model.display()
            )?;
            writeln!(output, "Routing: {}", defaults.routing_mode.as_str())?;
            if defaults.routing_mode == RoutingMode::Automatic {
                writeln!(
                    output,
                    "Cross-provider task data transfer: {}",
                    if defaults.allow_cross_provider_data_transfer {
                        "allowed"
                    } else {
                        "blocked"
                    }
                )?;
                match defaults.fallback_budget_micro_usd {
                    Some(budget) => writeln!(
                        output,
                        "Bounded fallback: enabled (aggregate estimate ceiling ${:.6})",
                        budget as f64 / 1_000_000.0
                    )?,
                    None => writeln!(output, "Bounded fallback: disabled")?,
                }
            }
        }
        None => writeln!(output, "No saved provider/model defaults.")?,
    }
    let credential_count = shared_count + isolated_count;
    if credential_count == 0 {
        writeln!(output, "Stored credentials: none")?;
    } else {
        writeln!(
            output,
            "Stored credentials: present ({credential_count} field(s); values hidden)"
        )?;
        if shared_count != 0 {
            writeln!(
                output,
                "Encrypted credential file: {}",
                paths.credentials.display()
            )?;
        }
        if isolated_count != 0 {
            writeln!(
                output,
                "Encrypted NVIDIA NIM credential file: {}",
                paths.nvidia_nim_credentials().display()
            )?;
        }
    }
    if config_override {
        writeln!(
            output,
            "KRYPPER_CONFIG is set and overrides these saved model defaults for task runs."
        )?;
    }
    if profile_count == 0 {
        writeln!(output, "Provider profiles: none")?;
    } else {
        writeln!(
            output,
            "Provider profiles: {profile_count} configured ({})",
            paths.provider_profiles.display()
        )?;
    }
    writeln!(
        output,
        "Environment values override saved credentials. Use `krypper setup --reset` to remove these per-user settings."
    )?;
    Ok(())
}
