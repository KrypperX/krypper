use super::super::config::ModelDefaults;
use super::super::model_catalog::{cache_path_for_user_settings, load_catalog};
use super::super::settings::{valid_credential, CredentialStore, UserSettingsPaths};
use crate::brain::{
    provider_descriptor_by_selector, provider_descriptors, validate_model_name_for_provider,
    AnthropicWorkspaceId, AuthFieldRole, CloudflareAccountId, CloudflareGatewayId,
    ProviderDescriptor,
};
use std::io::{self, Read, Write};

pub(super) fn choose_provider(
    input: &mut dyn Read,
    output: &mut dyn Write,
    existing_defaults: Option<&ModelDefaults>,
) -> io::Result<Option<ProviderDescriptor>> {
    let current = existing_defaults
        .and_then(|defaults| {
            provider_descriptor_by_selector(defaults.provider.as_deref().unwrap_or("ollama"))
        })
        .copied();
    let default_provider = current.or_else(|| provider_descriptors().first().copied());
    writeln!(output, "Choose a model provider:")?;
    for (index, provider) in provider_descriptors().iter().enumerate() {
        let current_marker = if current.is_some_and(|current| current.selector == provider.selector)
        {
            " (current)"
        } else {
            ""
        };
        let credential_hint = if provider.auth_fields.is_empty() {
            "no credentials needed"
        } else {
            "credentials needed"
        };
        writeln!(
            output,
            "  {}. {} — {}{}",
            index + 1,
            provider.setup_label,
            credential_hint,
            current_marker
        )?;
    }
    let default_index = default_provider
        .and_then(|provider| {
            provider_descriptors()
                .iter()
                .position(|candidate| candidate.selector == provider.selector)
        })
        .map_or(1, |index| index + 1);
    loop {
        let prompt = if current.is_some() {
            format!("Provider [{default_index}; Enter keeps current; q cancels]: ")
        } else {
            format!("Provider [{default_index}; q cancels]: ")
        };
        let Some(value) = prompt_line(input, output, &prompt)? else {
            return Ok(None);
        };
        if value.eq_ignore_ascii_case("q") {
            return Ok(None);
        }
        if value.trim().is_empty() {
            return Ok(default_provider);
        }
        if let Ok(index) = value.trim().parse::<usize>() {
            if let Some(provider) = index
                .checked_sub(1)
                .and_then(|index| provider_descriptors().get(index))
            {
                return Ok(Some(*provider));
            }
        }
        if let Some(provider) = provider_descriptors().iter().find(|provider| {
            provider.selector.eq_ignore_ascii_case(value.trim())
                || provider.setup_label.eq_ignore_ascii_case(value.trim())
        }) {
            return Ok(Some(*provider));
        }
        writeln!(output, "Choose a provider number or name, or enter q.")?;
    }
}

pub(super) fn choose_model(
    input: &mut dyn Read,
    output: &mut dyn Write,
    provider: ProviderDescriptor,
    paths: &UserSettingsPaths,
    current_model: Option<&str>,
) -> io::Result<Option<String>> {
    let prompt = match current_model {
        Some(model) => format!(
            "Search offline models by name or ID (Enter keeps `{}`; q cancels): ",
            escape_terminal_text(model)
        ),
        None => {
            "Search offline models by name or ID (Enter to type a model ID; q cancels): ".to_owned()
        }
    };
    let Some(query) = prompt_line(input, output, &prompt)? else {
        return Ok(None);
    };
    let query = query.trim();
    if query.eq_ignore_ascii_case("q") {
        return Ok(None);
    }
    let query = query.to_owned();

    if query.is_empty() {
        if let Some(model) = current_model {
            return validate_model(provider.selector, model)
                .map(Some)
                .map_err(io::Error::other);
        }
        return prompt_model_id(input, output, provider);
    }
    let catalog = load_catalog(Some(&cache_path_for_user_settings(&paths.model)))
        .map_err(io::Error::other)?;
    if let Some(exact) = catalog.view.models.iter().find(|entry| {
        crate::catalog_data::provider_matches(provider.selector, &entry.model.provider)
            && entry.model.id.eq_ignore_ascii_case(&query)
    }) {
        return validate_model(provider.selector, &exact.model.id)
            .map(Some)
            .map_err(io::Error::other);
    }
    let query = query.to_ascii_lowercase();
    let candidates: Vec<_> = catalog
        .view
        .models
        .iter()
        .filter(|entry| {
            crate::catalog_data::provider_matches(provider.selector, &entry.model.provider)
        })
        .filter(|entry| {
            entry.model.id.to_ascii_lowercase().contains(&query)
                || entry.model.name.to_ascii_lowercase().contains(&query)
        })
        .take(20)
        .collect();
    if candidates.is_empty() {
        writeln!(
            output,
            "No catalog matches. You can still enter a model ID."
        )?;
        return prompt_model_id(input, output, provider);
    }
    for (index, model) in candidates.iter().enumerate() {
        writeln!(
            output,
            "  {}. {} ({})",
            index + 1,
            escape_terminal_text(&model.model.name),
            escape_terminal_text(&model.model.id)
        )?;
    }
    if candidates.len() == 20 {
        writeln!(
            output,
            "Showing the first 20 matches; use a narrower search if needed."
        )?;
    }
    loop {
        let Some(selection) = prompt_line(
            input,
            output,
            "Choose a number or enter a custom model ID [1; q cancels]: ",
        )?
        else {
            return Ok(None);
        };
        let selection = selection.trim();
        if selection.eq_ignore_ascii_case("q") {
            return Ok(None);
        }
        if selection.is_empty() {
            return Ok(Some(candidates[0].model.id.clone()));
        }
        if let Ok(index) = selection.parse::<usize>() {
            if let Some(candidate) = index.checked_sub(1).and_then(|index| candidates.get(index)) {
                return Ok(Some(candidate.model.id.clone()));
            }
        }
        match validate_model(provider.selector, selection) {
            Ok(model) => return Ok(Some(model)),
            Err(message) => writeln!(output, "{message}")?,
        }
    }
}

pub(super) fn prompt_model_id(
    input: &mut dyn Read,
    output: &mut dyn Write,
    provider: ProviderDescriptor,
) -> io::Result<Option<String>> {
    loop {
        let Some(model) = prompt_line(input, output, "Model ID (q cancels): ")? else {
            return Ok(None);
        };
        let model = model.trim();
        if model.eq_ignore_ascii_case("q") {
            return Ok(None);
        }
        match validate_model(provider.selector, model) {
            Ok(model) => return Ok(Some(model)),
            Err(message) => writeln!(output, "{message}")?,
        }
    }
}

pub(super) fn validate_model(provider: &str, model: &str) -> Result<String, &'static str> {
    let provider = crate::brain::ModelProvider::parse(provider).ok_or("unsupported provider")?;
    validate_model_name_for_provider(model, provider)?;
    Ok(model.to_owned())
}

#[derive(Debug)]
pub(super) enum SetupInputError {
    DisplayGuidance(io::Error),
    CredentialPreference(io::Error),
    ReadInput(io::Error),
    HiddenInput(io::Error),
    DisplayPrompt(io::Error),
    InvalidAccountId,
    Cancelled,
    InvalidGatewayId,
    InvalidWorkspaceId,
    InvalidApiKeyMetadata,
    InvalidValue,
}

impl std::fmt::Display for SetupInputError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::DisplayGuidance(_) => "could not display setup guidance",
            Self::CredentialPreference(_) => "could not read credential preference",
            Self::ReadInput(_) => "could not read interactive input",
            Self::HiddenInput(_) => "could not read hidden input; no credential was saved",
            Self::DisplayPrompt(_) => "could not display setup prompt",
            Self::InvalidAccountId => "invalid Cloudflare Account ID",
            Self::Cancelled => "setup cancelled; no settings were changed",
            Self::InvalidGatewayId => "invalid Cloudflare AI Gateway ID",
            Self::InvalidWorkspaceId => "invalid Anthropic Workspace ID",
            Self::InvalidApiKeyMetadata => "provider API key metadata is invalid",
            Self::InvalidValue => "value must be nonempty and contain no control characters",
        })
    }
}

impl std::error::Error for SetupInputError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::DisplayGuidance(cause)
            | Self::CredentialPreference(cause)
            | Self::ReadInput(cause)
            | Self::HiddenInput(cause)
            | Self::DisplayPrompt(cause) => Some(cause),
            _ => None,
        }
    }
}

pub(super) fn collect_credentials(
    input: &mut dyn Read,
    output: &mut dyn Write,
    provider: ProviderDescriptor,
    credentials: &mut CredentialStore,
) -> Result<(), SetupInputError> {
    for field in provider.auth_fields {
        match field.role {
            AuthFieldRole::ApiKey if field.secret => {
                let saved = credentials.get(field.name).is_some();
                if std::env::var_os(field.name).is_some() {
                    writeln!(
                        output,
                        "{} is set in the environment and overrides the saved credential while set.",
                        field.name
                    )
                    .map_err(SetupInputError::DisplayGuidance)?;
                }
                if saved
                    && prompt_yes_no(
                        input,
                        output,
                        &format!("Keep the saved {} credential? [Y/n] ", field.name),
                        true,
                    )
                    .map_err(SetupInputError::CredentialPreference)?
                {
                    continue;
                }
                credentials.insert(
                    field.name,
                    prompt_required_secret(output, field.setup_prompt)?,
                );
            }
            AuthFieldRole::CloudflareAccountId => {
                let account_id = prompt_required_line(input, output, field.setup_prompt)?;
                CloudflareAccountId::try_from(account_id.as_str())
                    .map_err(|_| SetupInputError::InvalidAccountId)?;
                credentials.insert(field.name, account_id);
            }
            AuthFieldRole::CloudflareGatewayId => {
                let gateway_id = prompt_line(input, output, field.setup_prompt)
                    .map_err(SetupInputError::ReadInput)?
                    .ok_or(SetupInputError::Cancelled)?;
                if gateway_id.trim().is_empty() {
                    credentials.remove(field.name);
                } else {
                    let gateway_id = gateway_id.trim().to_owned();
                    CloudflareGatewayId::try_from(gateway_id.as_str())
                        .map_err(|_| SetupInputError::InvalidGatewayId)?;
                    credentials.insert(field.name, gateway_id);
                }
            }
            AuthFieldRole::AnthropicWorkspaceId => {
                let workspace_id = prompt_line(input, output, field.setup_prompt)
                    .map_err(SetupInputError::ReadInput)?
                    .ok_or(SetupInputError::Cancelled)?;
                if workspace_id.trim().is_empty() {
                    credentials.remove(field.name);
                } else {
                    let workspace_id = workspace_id.trim();
                    if AnthropicWorkspaceId::try_from(workspace_id).is_err() {
                        return Err(SetupInputError::InvalidWorkspaceId);
                    }
                    credentials.insert(field.name, workspace_id.to_owned());
                }
            }
            AuthFieldRole::ApiKey => {
                return Err(SetupInputError::InvalidApiKeyMetadata);
            }
        }
    }
    Ok(())
}

pub(super) fn prompt_required_secret(
    output: &mut dyn Write,
    prompt: &str,
) -> Result<String, SetupInputError> {
    loop {
        let value = rpassword::prompt_password(prompt).map_err(SetupInputError::HiddenInput)?;
        if valid_credential(&value) {
            return Ok(value);
        }
        writeln!(
            output,
            "Value must be nonempty and contain no surrounding whitespace or control characters."
        )
        .map_err(SetupInputError::DisplayPrompt)?;
    }
}

pub(super) fn prompt_required_line(
    input: &mut dyn Read,
    output: &mut dyn Write,
    prompt: &str,
) -> Result<String, SetupInputError> {
    let value = prompt_line(input, output, prompt)
        .map_err(SetupInputError::ReadInput)?
        .ok_or(SetupInputError::Cancelled)?;
    let value = value.trim().to_owned();
    if value.is_empty() || value.chars().any(char::is_control) {
        return Err(SetupInputError::InvalidValue);
    }
    Ok(value)
}

pub(super) fn prompt_yes_no(
    input: &mut dyn Read,
    output: &mut dyn Write,
    prompt: &str,
    default: bool,
) -> io::Result<bool> {
    loop {
        let Some(value) = prompt_line(input, output, prompt)? else {
            return Ok(false);
        };
        match value.trim().to_ascii_lowercase().as_str() {
            "" => return Ok(default),
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => writeln!(output, "Please answer y or n.")?,
        }
    }
}

pub(super) fn prompt_line(
    input: &mut dyn Read,
    output: &mut dyn Write,
    prompt: &str,
) -> io::Result<Option<String>> {
    write!(output, "{prompt}")?;
    output.flush()?;
    let mut bytes = Vec::new();
    let mut byte = [0_u8; 1];
    loop {
        match input.read(&mut byte)? {
            0 if bytes.is_empty() => return Ok(None),
            0 => break,
            _ if byte[0] == b'\n' => break,
            _ if byte[0] != b'\r' => bytes.push(byte[0]),
            _ => {}
        }
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "input must be UTF-8"))
}

pub(super) fn provider_label(provider: &str) -> &str {
    provider_descriptor_by_selector(provider).map_or(provider, |descriptor| descriptor.setup_label)
}

pub(super) fn escape_terminal_text(value: &str) -> String {
    let mut escaped = String::new();
    for character in value.chars() {
        if character.is_control() {
            escaped.extend(character.escape_default());
        } else {
            escaped.push(character);
        }
    }
    escaped
}
