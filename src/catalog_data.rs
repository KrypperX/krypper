//! Offline, vendored models.dev catalog. Informational only: not a provider allowlist.
//! User configuration and provider routing remain authoritative.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::OnceLock;

/// Match a built-in provider selector to catalog IDs from its trusted
/// descriptor. Catalog records remain descriptive only.
pub fn provider_matches(selector: &str, catalog_provider: &str) -> bool {
    crate::brain::provider_catalog_matches(selector, catalog_provider)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSpec {
    pub provider: String,
    pub id: String,
    pub name: String,
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub tool_calling: Option<bool>,
    pub reasoning: Option<bool>,
    pub status: Option<String>,
    pub modalities: Option<Value>,
}

/// Borrowed lookups over one immutable, sorted model snapshot.
pub struct ModelCatalogIndex {
    rows: Vec<ModelSpec>,
}

impl ModelCatalogIndex {
    /// All records in deterministic provider and model order.
    pub fn rows(&self) -> &[ModelSpec] {
        &self.rows
    }

    /// Records for an exact catalog provider ID, without consulting routing.
    pub fn for_catalog_provider(&self, provider: &str) -> &[ModelSpec] {
        let start = self
            .rows
            .partition_point(|row| row.provider.as_str() < provider);
        let end = self.rows[start..].partition_point(|row| row.provider.as_str() == provider);
        &self.rows[start..start + end]
    }

    /// Return a descriptive record for an exact provider/model identity.
    /// Unknown IDs are not errors and no fallback to another provider occurs.
    pub fn get(&self, catalog_provider: &str, model_id: &str) -> Option<&ModelSpec> {
        let rows = self.for_catalog_provider(catalog_provider);
        let start = rows.partition_point(|row| row.id.as_str() < model_id);
        rows.get(start).filter(|row| row.id == model_id)
    }

    /// Iterate provider groups without cloning the model records.
    pub fn catalog_providers(&self) -> impl Iterator<Item = (&str, &[ModelSpec])> {
        self.rows
            .chunk_by(|left, right| left.provider == right.provider)
            .map(|rows| (rows[0].provider.as_str(), rows))
    }
}

static EMBEDDED_MODEL_INDEX: OnceLock<Result<ModelCatalogIndex, String>> = OnceLock::new();

/// Parse the bundled snapshot once. No disk cache, network or user settings are
/// consulted; refreshed user catalogs remain separate.
pub fn embedded_model_index() -> Result<&'static ModelCatalogIndex, serde_json::Error> {
    EMBEDDED_MODEL_INDEX
        .get_or_init(|| {
            let result: Result<_, serde_json::Error> = (|| {
                let records =
                    serde_json::from_str(include_str!("../snapshots/models-dev/api.json"))?;
                let rows = parse_records(records)?;
                Ok(ModelCatalogIndex { rows })
            })();
            result.map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(<serde_json::Error as serde::de::Error>::custom)
}

/// Return an owned copy of the bundled offline model records.
pub fn models() -> Result<Vec<ModelSpec>, serde_json::Error> {
    Ok(embedded_model_index()?.rows().to_vec())
}

fn parse_records(records: Vec<Value>) -> Result<Vec<ModelSpec>, serde_json::Error> {
    let mut result: Vec<ModelSpec> = records
        .into_iter()
        .map(|record| {
            let provider = record
                .get("provider")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    <serde_json::Error as serde::de::Error>::custom(
                        "catalog record requires a non-empty string `provider`",
                    )
                })?
                .to_owned();
            let id = record
                .get("id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    <serde_json::Error as serde::de::Error>::custom(
                        "catalog record requires a non-empty string `id`",
                    )
                })?
                .to_owned();
            Ok(ModelSpec {
                provider,
                name: record
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(&id)
                    .to_owned(),
                context_window: record.get("context_window").and_then(Value::as_u64),
                max_output_tokens: record.get("max_output_tokens").and_then(Value::as_u64),
                tool_calling: record.get("tool_calling").and_then(Value::as_bool),
                reasoning: record.get("reasoning").and_then(Value::as_bool),
                status: record
                    .get("status")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                modalities: record.get("modalities").cloned(),
                id,
            })
        })
        .collect::<Result<Vec<_>, serde_json::Error>>()?;
    result.sort_by(|a, b| (&a.provider, &a.id).cmp(&(&b.provider, &b.id)));
    Ok(result)
}

/// Unknown models are not rejected; the catalog is descriptive, not restrictive.
pub fn lookup(provider: &str, model_id: &str) -> Result<Option<ModelSpec>, serde_json::Error> {
    let index = embedded_model_index()?;
    let Some(descriptor) = crate::brain::provider_descriptor_by_selector(provider) else {
        return Ok(None);
    };
    // Preserve the previous first match in provider order when catalog IDs
    // overlap, such as the Workers AI and AI Gateway catalogs.
    Ok(descriptor
        .catalog_provider_ids
        .iter()
        .filter_map(|id| index.get(id, model_id))
        .min_by(|left, right| left.provider.cmp(&right.provider))
        .cloned())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn snapshot_has_models() {
        let all = models().expect("valid vendored JSON");
        assert!(!all.is_empty());
        assert!(all
            .windows(2)
            .all(|w| (&w[0].provider, &w[0].id) <= (&w[1].provider, &w[1].id)));
    }
    #[test]
    fn embedded_model_index_is_reused_and_owns_catalog_records() {
        let index = embedded_model_index().unwrap();
        assert!(std::ptr::eq(index, embedded_model_index().unwrap()));
        let all = models().unwrap();
        assert_eq!(&all, index.rows());
        assert_eq!(
            index
                .catalog_providers()
                .map(|(_, rows)| rows.len())
                .sum::<usize>(),
            all.len()
        );
        let built_in = index
            .get("openai", "gpt-4.1")
            .expect("embedded OpenAI record");
        assert_eq!(
            lookup("openai", "gpt-4.1").unwrap().as_ref(),
            Some(built_in)
        );
        let mut owned = models().unwrap();
        owned[0].name.clear();
        assert_ne!(owned[0].name, index.rows()[0].name);
    }

    #[test]
    fn catalog_index_separates_identical_model_ids_and_keeps_unknowns() {
        let rows = parse_records(vec![
            serde_json::json!({"provider":"b","id":"shared","context_window":200,"tool_calling":true}),
            serde_json::json!({"provider":"a","id":"shared","context_window":100}),
            serde_json::json!({"provider":"a","id":"other"}),
        ]).unwrap();
        let index = ModelCatalogIndex { rows };
        let from_a = index.get("a", "shared").unwrap();
        let from_b = index.get("b", "shared").unwrap();
        assert_eq!(
            (from_a.context_window, from_a.tool_calling),
            (Some(100), None)
        );
        assert_eq!(
            (from_b.context_window, from_b.tool_calling),
            (Some(200), Some(true))
        );
        assert!(index.get("c", "shared").is_none());
        assert!(index.get("a", "SHARED").is_none());
        assert!(index.get("b", "other").is_none());
        assert_eq!(index.for_catalog_provider("a").len(), 2);
        assert!(index.for_catalog_provider("unknown").is_empty());
    }

    #[test]
    fn trusted_lookup_matches_the_previous_sorted_catalog_selection() {
        let all = embedded_model_index().unwrap().rows();
        for selector in [
            "cloudflare",
            "cloudflare-ai-gateway",
            "gemini",
            "nvidia_nim",
        ] {
            let matched: Vec<_> = all
                .iter()
                .filter(|row| provider_matches(selector, &row.provider))
                .collect();
            assert!(!matched.is_empty(), "{selector}");
            for row in matched {
                let expected = all.iter().find(|candidate| {
                    candidate.id == row.id && provider_matches(selector, &candidate.provider)
                });
                assert_eq!(lookup(selector, &row.id).unwrap().as_ref(), expected);
            }
        }
    }

    #[test]
    fn unknown_model_is_not_an_error() {
        assert!(lookup("unknown-provider", "custom-model")
            .unwrap()
            .is_none());
    }

    #[test]
    fn malformed_catalog_identity_is_rejected() {
        let record = serde_json::json!({ "provider": "openai" });
        assert!(parse_records(vec![record]).is_err());
    }

    #[test]
    fn cloudflare_selectors_match_workers_ai_and_gateway_catalogs() {
        assert!(provider_matches("cloudflare", "cloudflare-workers-ai"));
        assert!(!provider_matches("cloudflare", "cloudflare-ai-gateway"));
        assert!(provider_matches(
            "cloudflare-ai-gateway",
            "cloudflare-ai-gateway"
        ));
        assert!(provider_matches(
            "cloudflare-ai-gateway",
            "cloudflare-workers-ai"
        ));
        assert!(!provider_matches("cloudflare-ai-gateway", "openai"));
    }

    #[test]
    fn gemini_selector_matches_google_catalog_records() {
        assert!(provider_matches("gemini", "google"));
        assert!(!provider_matches("gemini", "google-vertex"));
    }
}
