//! Read-only provider discovery; catalog metadata never defines connections.

use crate::brain::{
    provider_descriptors, AuthFieldRole, DecisionProtocol, ProviderDescriptor, ProviderEndpoint,
};
use crate::catalog_data;
use serde::Serialize;
use std::collections::BTreeMap;
use std::io;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderConnectionMethod {
    ApiKey,
    LocalRuntime,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderDirectoryProtocol {
    OllamaChat,
    GeminiGenerateContent,
    Responses,
    AnthropicMessages,
    CompatibleChat,
}

/// A trusted field's name and requirements, never its value.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct ConnectionField {
    pub name: &'static str,
    pub required: bool,
    pub secret: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ProviderDirectoryEntry {
    pub id: String,
    pub label: String,
    pub aliases: &'static [&'static str],
    pub catalog_ids: Vec<String>,
    pub catalog_model_count: usize,
    /// Absent for a catalog-only provider. Does not establish feature support.
    pub protocol: Option<ProviderDirectoryProtocol>,
    pub connection_methods: Vec<ProviderConnectionMethod>,
    pub connection_fields: Vec<ConnectionField>,
    /// None when account settings were not inspected.
    pub configured: Option<bool>,
    /// None when no evidence was checked for this account and model.
    pub live_verified: Option<bool>,
}

impl ProviderDirectoryEntry {
    /// Matches trusted selectors and aliases or a descriptive catalog ID.
    /// One catalog ID can describe more than one connection.
    pub fn matches(&self, id: &str) -> bool {
        self.id == id || self.aliases.contains(&id) || self.catalog_ids.iter().any(|key| key == id)
    }
}

/// Joins the shipped model snapshot to trusted built-ins. Does not load user
/// settings, inspect credentials, refresh the catalog, or make a request.
pub fn browse() -> io::Result<Vec<ProviderDirectoryEntry>> {
    let index = catalog_data::embedded_model_index().map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, "invalid embedded model catalog")
    })?;
    let mut counts = BTreeMap::new();
    for (id, models) in index.catalog_providers() {
        if !is_catalog_id(id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid provider ID in embedded model catalog",
            ));
        }
        counts.insert(id.to_owned(), models.len());
    }
    Ok(join(&counts, provider_descriptors()))
}

fn is_catalog_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_' | b'.'))
}

fn join(
    counts: &BTreeMap<String, usize>,
    trusted: &[ProviderDescriptor],
) -> Vec<ProviderDirectoryEntry> {
    let mut entries = BTreeMap::new();
    for descriptor in trusted {
        let id = descriptor.selector.to_owned();
        let protocol = match descriptor.protocol {
            DecisionProtocol::OllamaChat => ProviderDirectoryProtocol::OllamaChat,
            DecisionProtocol::GeminiGenerateContent => {
                ProviderDirectoryProtocol::GeminiGenerateContent
            }
            DecisionProtocol::Responses => ProviderDirectoryProtocol::Responses,
            DecisionProtocol::AnthropicMessages => ProviderDirectoryProtocol::AnthropicMessages,
            DecisionProtocol::CompatibleChat => ProviderDirectoryProtocol::CompatibleChat,
        };
        let connection_methods = match descriptor.endpoint {
            ProviderEndpoint::LocalOllama => vec![ProviderConnectionMethod::LocalRuntime],
            _ if descriptor.auth_field(AuthFieldRole::ApiKey).is_some() => {
                vec![ProviderConnectionMethod::ApiKey]
            }
            _ => Vec::new(),
        };
        entries.insert(
            id.clone(),
            ProviderDirectoryEntry {
                id,
                label: descriptor.setup_label.to_owned(),
                aliases: descriptor.aliases,
                catalog_ids: descriptor
                    .catalog_provider_ids
                    .iter()
                    .map(|id| (*id).to_owned())
                    .collect(),
                catalog_model_count: descriptor
                    .catalog_provider_ids
                    .iter()
                    .filter_map(|id| counts.get(*id))
                    .sum(),
                protocol: Some(protocol),
                connection_methods,
                connection_fields: descriptor
                    .auth_fields
                    .iter()
                    .map(|field| ConnectionField {
                        name: field.name,
                        required: field.required,
                        secret: field.secret,
                    })
                    .collect(),
                configured: None,
                live_verified: None,
            },
        );
    }
    for (id, count) in counts {
        // Catalog IDs named in a trusted descriptor are already represented by
        // that descriptor. No data from the snapshot selects an endpoint or auth.
        if trusted
            .iter()
            .any(|descriptor| descriptor.catalog_provider_ids.contains(&id.as_str()))
        {
            continue;
        }
        entries
            .entry(id.clone())
            .or_insert_with(|| ProviderDirectoryEntry {
                id: id.clone(),
                label: id.clone(),
                aliases: &[],
                catalog_ids: vec![id.clone()],
                catalog_model_count: *count,
                protocol: None,
                connection_methods: Vec::new(),
                connection_fields: Vec::new(),
                configured: None,
                live_verified: None,
            });
    }
    entries.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_only_grants_connection_metadata_to_trusted_descriptors() {
        let counts = BTreeMap::from([
            ("nvidia".to_owned(), 3),
            ("openai-chatgpt".to_owned(), 5),
            ("google".to_owned(), 7),
            ("cloudflare-workers-ai".to_owned(), 11),
        ]);
        let entries = join(&counts, provider_descriptors());
        assert!(entries.windows(2).all(|pair| pair[0].id < pair[1].id));
        let entry = |id| entries.iter().find(|entry| entry.id == id).unwrap();
        let advisory = entry("openai-chatgpt");
        assert!(advisory.connection_methods.is_empty());
        assert!(advisory.connection_fields.is_empty());
        assert_eq!(advisory.protocol, None);
        let nvidia = entry("nvidia_nim");
        assert_eq!(nvidia.catalog_model_count, 3);
        assert!(nvidia.matches("nvidia"));
        assert_eq!(
            nvidia.connection_methods,
            [ProviderConnectionMethod::ApiKey]
        );
        assert!(entry("gemini").matches("google"));
        assert_eq!(entry("gemini").catalog_model_count, 7);
        assert!(!entries.iter().any(|entry| entry.id == "google"));
        assert_eq!(entry("cloudflare").catalog_model_count, 11);
        assert_eq!(entry("cloudflare-ai-gateway").catalog_model_count, 11);
        assert_eq!(
            entry("ollama").connection_methods,
            [ProviderConnectionMethod::LocalRuntime]
        );
        assert!(entry("ollama").connection_fields.is_empty());
        assert_eq!(
            entry("openai").connection_methods,
            [ProviderConnectionMethod::ApiKey]
        );
        assert!(entry("openai")
            .connection_fields
            .iter()
            .any(|field| field.secret && field.required));
        assert!(entries
            .iter()
            .all(|entry| entry.configured.is_none() && entry.live_verified.is_none()));
        assert!(!is_catalog_id("bad\x1b[2J"));
    }
}
