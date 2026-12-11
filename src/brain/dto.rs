//! Deserialization types for Ollama chat responses.

use serde::{Deserialize, Deserializer};
use serde_json::Value;

#[derive(Deserialize)]
pub(crate) struct OllamaChatResponse {
    pub(super) message: Option<OllamaMessage>,
    pub(super) done: Option<bool>,
    pub(super) done_reason: Option<String>,
    pub(super) error: Option<Value>,
    pub(super) prompt_eval_count: Option<Value>,
    pub(super) eval_count: Option<Value>,
}

impl OllamaChatResponse {
    pub(super) fn reports_unsuccessful_completion(&self) -> bool {
        self.error.is_some()
            || self.done == Some(false)
            || self
                .done_reason
                .as_deref()
                .is_some_and(|reason| reason != "stop")
    }
}

#[derive(Deserialize)]
pub(crate) struct OllamaMessage {
    pub(super) role: OllamaMessageRole,
    #[serde(default)]
    pub(super) content: Option<String>,
    #[serde(default)]
    pub(super) tool_calls: Vec<OllamaToolCall>,
}

#[derive(Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum OllamaMessageRole {
    Assistant,
    User,
    System,
    Tool,
}

#[derive(Deserialize)]
pub(crate) struct OllamaToolCall {
    #[serde(default, deserialize_with = "deserialize_present_tool_call_id")]
    pub(super) id: Option<String>,
    pub(super) function: OllamaFunctionCall,
}

fn deserialize_present_tool_call_id<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    String::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
pub(crate) struct OllamaFunctionCall {
    pub(super) name: String,
    pub(super) arguments: Value,
}
