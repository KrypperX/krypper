//! Bounded assembly of Gemini Developer API GenerateContent SSE candidates.

use crate::brain::limits::MAX_STREAMED_TOOL_ARGUMENT_BYTES;
use crate::brain::{ModelError, ModelProvider};
use crate::contracts::sse::SseFrame;
use serde_json::{json, Value};

#[derive(Default)]
pub(in crate::brain::providers) struct GeminiStream {
    function_call: Option<Value>,
    stopped: bool,
}

fn invalid(message: &'static str) -> ModelError {
    ModelError::ProviderInvalidToolCall(ModelProvider::Gemini, message)
}

impl GeminiStream {
    pub(in crate::brain::providers) fn push(&mut self, frame: SseFrame) -> Result<(), ModelError> {
        if frame.event.is_some() {
            return Err(invalid("unexpected named Gemini stream event"));
        }
        let response: Value = serde_json::from_str(&frame.data)
            .map_err(|_| ModelError::ProviderInvalidJson(ModelProvider::Gemini))?;
        let object = response
            .as_object()
            .ok_or_else(|| invalid("invalid streamed response"))?;
        if object.contains_key("error") {
            return Err(invalid("provider reported a stream error"));
        }
        if response.pointer("/promptFeedback/blockReason").is_some() {
            return Err(invalid("provider blocked the streamed prompt"));
        }
        let candidates = match object.get("candidates") {
            None if object.get("usageMetadata").is_some_and(Value::is_object) => return Ok(()),
            Some(value) => value
                .as_array()
                .ok_or_else(|| invalid("invalid streamed candidates"))?,
            _ => return Err(invalid("missing streamed candidate")),
        };
        if candidates.is_empty() && object.get("usageMetadata").is_some_and(Value::is_object) {
            return Ok(());
        }
        if self.stopped || candidates.len() != 1 {
            return Err(invalid("expected one streamed candidate before completion"));
        }
        let candidate = candidates[0]
            .as_object()
            .ok_or_else(|| invalid("invalid streamed candidate"))?;
        if candidate
            .get("index")
            .is_some_and(|index| index.as_u64() != Some(0))
        {
            return Err(invalid("unexpected streamed candidate index"));
        }
        if let Some(content) = candidate.get("content") {
            let content = content
                .as_object()
                .ok_or_else(|| invalid("invalid streamed candidate content"))?;
            if content
                .get("role")
                .is_some_and(|role| role.as_str() != Some("model"))
            {
                return Err(invalid("unexpected streamed content role"));
            }
            let parts = content
                .get("parts")
                .and_then(Value::as_array)
                .ok_or_else(|| invalid("invalid streamed candidate parts"))?;
            for part in parts {
                let part = part
                    .as_object()
                    .ok_or_else(|| invalid("invalid streamed part"))?;
                if let Some(call) = part.get("functionCall") {
                    if self.function_call.is_some()
                        || !call.get("args").is_some_and(Value::is_object)
                        || call.get("partialArgs").is_some()
                        || call.get("willContinue").is_some()
                    {
                        return Err(invalid("expected one complete streamed function call"));
                    }
                    let size = serde_json::to_vec(&call["args"])
                        .map_err(|_| ModelError::ProviderInvalidJson(ModelProvider::Gemini))?
                        .len();
                    if size > MAX_STREAMED_TOOL_ARGUMENT_BYTES {
                        return Err(ModelError::ProviderResponseTooLarge(ModelProvider::Gemini));
                    }
                    self.function_call = Some(call.clone());
                }
            }
        } else if !candidate.contains_key("finishReason") {
            return Err(invalid("missing streamed content before completion"));
        }
        if let Some(reason) = candidate.get("finishReason") {
            match reason.as_str() {
                Some("") => {}
                Some("STOP") => self.stopped = true,
                Some(_) | None => {
                    return Err(invalid(
                        "provider did not finish the streamed candidate normally",
                    ));
                }
            }
        }
        Ok(())
    }

    pub(in crate::brain::providers) fn finish(self) -> Result<Vec<u8>, ModelError> {
        if !self.stopped {
            return Err(invalid("missing streamed candidate completion"));
        }
        let call = self
            .function_call
            .ok_or_else(|| invalid("missing streamed function call"))?;
        // Feed only the complete call to the existing Gemini action validator.
        serde_json::to_vec(&json!({
            "candidates": [{
                "finishReason": "STOP",
                "content": {"role": "model", "parts": [{"functionCall": call}]}
            }]
        }))
        .map_err(|_| ModelError::ProviderInvalidJson(ModelProvider::Gemini))
    }
}
