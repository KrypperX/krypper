//! Assembly for the fixed Groq Chat Completions SSE pilot.

use crate::brain::limits::MAX_STREAMED_TOOL_ARGUMENT_BYTES;
use crate::brain::{ModelError, ModelProvider, OpenAiCompatibleProvider};
use crate::contracts::sse::SseFrame;
use serde_json::{json, Value};

const PROVIDER: ModelProvider = ModelProvider::OpenAiCompatible(OpenAiCompatibleProvider::Groq);

#[derive(Default)]
pub(in crate::brain::providers) struct GroqStream {
    id: Option<String>,
    name: Option<String>,
    kind_seen: bool,
    arguments: String,
    tool_finished: bool,
    done: bool,
    usage: Option<Value>,
}

fn invalid(message: &'static str) -> ModelError {
    ModelError::ProviderInvalidToolCall(PROVIDER, message)
}

impl GroqStream {
    pub(in crate::brain::providers) fn push(&mut self, frame: SseFrame) -> Result<(), ModelError> {
        if self.done || frame.event.is_some() {
            return Err(invalid("unexpected streamed event"));
        }
        if frame.data == "[DONE]" {
            if !self.tool_finished {
                return Err(invalid("stream ended before a tool-call finish"));
            }
            self.done = true;
            return Ok(());
        }
        let event: Value = serde_json::from_str(&frame.data)
            .map_err(|_| ModelError::ProviderInvalidJson(PROVIDER))?;
        let object = event
            .as_object()
            .ok_or_else(|| invalid("invalid streamed chunk"))?;
        if object.contains_key("error") {
            return Err(invalid("provider reported a stream error"));
        }
        let choices = event["choices"]
            .as_array()
            .ok_or_else(|| invalid("missing streamed choices"))?;
        let usage = event.get("usage").filter(|usage| usage.is_object());
        if let Some(usage) = usage {
            self.usage = Some(usage.clone());
        }
        if choices.is_empty() && self.tool_finished && usage.is_some() {
            return Ok(());
        }
        if self.tool_finished || choices.len() != 1 || choices[0]["index"].as_u64() != Some(0) {
            return Err(invalid("expected one streamed choice before completion"));
        }
        let choice = &choices[0];
        let delta = choice["delta"]
            .as_object()
            .ok_or_else(|| invalid("missing streamed delta"))?;
        if delta
            .get("role")
            .is_some_and(|role| role.as_str() != Some("assistant"))
        {
            return Err(invalid("unexpected streamed role"));
        }
        if let Some(calls) = delta.get("tool_calls").filter(|value| !value.is_null()) {
            let calls = calls
                .as_array()
                .ok_or_else(|| invalid("invalid streamed tool calls"))?;
            if let [call] = calls.as_slice() {
                self.push_call(call)?;
            } else if !calls.is_empty() {
                return Err(invalid("expected at most one streamed tool call"));
            }
        }
        if let Some(reason) = choice.get("finish_reason").filter(|value| !value.is_null()) {
            if reason.as_str() != Some("tool_calls") || !self.kind_seen || self.name.is_none() {
                return Err(invalid(
                    "provider did not finish one streamed function call",
                ));
            }
            self.tool_finished = true;
        }
        Ok(())
    }

    fn push_call(&mut self, call: &Value) -> Result<(), ModelError> {
        if call["index"].as_u64() != Some(0) {
            return Err(invalid("unexpected streamed tool-call index"));
        }
        if let Some(id) = call.get("id").filter(|id| !id.is_null()) {
            let id = id
                .as_str()
                .ok_or_else(|| invalid("invalid streamed tool-call ID"))?;
            if self.id.is_some() || id.len() > 256 {
                return Err(invalid("duplicate or oversized streamed tool-call ID"));
            }
            self.id = Some(id.to_owned());
        }
        if let Some(kind) = call.get("type").filter(|kind| !kind.is_null()) {
            if self.kind_seen || kind.as_str() != Some("function") {
                return Err(invalid("duplicate or unexpected streamed tool-call type"));
            }
            self.kind_seen = true;
        }
        let function = call["function"]
            .as_object()
            .ok_or_else(|| invalid("missing streamed function"))?;
        if let Some(name) = function.get("name").filter(|name| !name.is_null()) {
            let name = name
                .as_str()
                .ok_or_else(|| invalid("invalid streamed function name"))?;
            if self.name.is_some() || name.len() > 256 {
                return Err(invalid("duplicate or oversized streamed function name"));
            }
            self.name = Some(name.to_owned());
        }
        if let Some(arguments) = function
            .get("arguments")
            .filter(|arguments| !arguments.is_null())
        {
            let arguments = arguments
                .as_str()
                .ok_or_else(|| invalid("non-text streamed arguments"))?;
            if self.arguments.len().saturating_add(arguments.len())
                > MAX_STREAMED_TOOL_ARGUMENT_BYTES
            {
                return Err(ModelError::ProviderResponseTooLarge(PROVIDER));
            }
            self.arguments.push_str(arguments);
        }
        Ok(())
    }

    pub(in crate::brain::providers) fn finish(self) -> Result<Vec<u8>, ModelError> {
        if !self.done {
            return Err(invalid("missing streamed completion marker"));
        }
        // Reuse the same action, tool ID, and argument validation as the ordinary response.
        let mut call = json!({
            "type": "function",
            "function": {"name": self.name, "arguments": self.arguments}
        });
        if let Some(id) = self.id {
            call["id"] = json!(id);
        }
        serde_json::to_vec(&json!({
            "choices": [{"finish_reason":"tool_calls", "message":{"role":"assistant", "tool_calls":[call]}}],
            "usage": self.usage
        })).map_err(|_| ModelError::ProviderInvalidJson(PROVIDER))
    }
}
