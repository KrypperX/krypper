//! Bounded assembly of OpenAI-compatible chat-completion SSE with provider-specific framing.

use crate::brain::limits::MAX_STREAMED_TOOL_ARGUMENT_BYTES;
use crate::brain::{ModelError, ModelProvider, OpenAiCompatibleProvider};
use crate::contracts::sse::SseFrame;
use crate::contracts::tool_call_id::ToolCallId;
use serde_json::{json, Value};

#[derive(Clone, Copy, Default)]
enum Framing {
    #[default]
    Groq,
    DeepSeek,
}

impl Framing {
    fn provider(self) -> ModelProvider {
        ModelProvider::OpenAiCompatible(match self {
            Self::Groq => OpenAiCompatibleProvider::Groq,
            Self::DeepSeek => OpenAiCompatibleProvider::DeepSeek,
        })
    }

    fn invalid_json(self) -> ModelError {
        ModelError::ProviderInvalidJson(self.provider())
    }

    fn invalid_call(self, message: &'static str) -> ModelError {
        ModelError::ProviderInvalidToolCall(self.provider(), message)
    }

    fn terminal_choice_usage(self) -> bool {
        !matches!(self, Self::Groq)
    }
}

// The DeepSeek Chat Completions terminal usage envelope defines three required
// integer token counts, with total equal to prompt plus completion.
fn valid_deepseek_terminal_usage(usage: &Value) -> bool {
    let tokens = |field| usage.get(field).and_then(Value::as_u64);
    match (
        tokens("prompt_tokens"),
        tokens("completion_tokens"),
        tokens("total_tokens"),
    ) {
        (Some(prompt), Some(completion), Some(total)) => {
            prompt.checked_add(completion) == Some(total)
        }
        _ => false,
    }
}

/// Stateful, fail-closed assembler for one Chat Completions tool call.
/// The caller must confirm clean EOF before taking the assembled response.
#[derive(Default)]
pub(in crate::brain::providers) struct CompatibleStream {
    framing: Framing,
    name: String,
    arguments: String,
    call_id: Option<String>,
    saw_call: bool,
    saw_function_type: bool,
    finished: bool,
    done: bool,
    usage: Option<Value>,
    saw_usage_only_chunk: bool,
}

impl CompatibleStream {
    pub(in crate::brain::providers) fn deepseek() -> Self {
        Self {
            framing: Framing::DeepSeek,
            ..Self::default()
        }
    }

    pub(in crate::brain::providers) fn push(&mut self, frame: SseFrame) -> Result<(), ModelError> {
        let framing = self.framing;
        if frame.event.is_some() {
            return Err(framing.invalid_json());
        }
        if self.done && frame.data.is_empty() {
            return Ok(());
        }
        if frame.data == "[DONE]" {
            if self.done {
                return Err(framing.invalid_call("duplicate terminal marker"));
            }
            if !self.finished || !self.saw_call {
                return Err(framing.invalid_call("stream ended before one finished tool call"));
            }
            self.done = true;
            return Ok(());
        }

        let response: Value =
            serde_json::from_str(&frame.data).map_err(|_| framing.invalid_json())?;
        let object = response.as_object().ok_or_else(|| framing.invalid_json())?;
        if object.contains_key("error") {
            return Err(framing.invalid_json());
        }
        let chunk_has_groq_usage =
            !framing.terminal_choice_usage() && self.consume_groq_metadata(object)?;
        if self.done {
            return Err(framing.invalid_call("data arrived after the terminal marker"));
        }
        let choices = object
            .get("choices")
            .and_then(Value::as_array)
            .ok_or_else(|| framing.invalid_call("missing streamed chat choices"))?;
        if choices.is_empty() {
            if framing.terminal_choice_usage() || !self.finished || self.saw_usage_only_chunk {
                return Err(framing.invalid_call("unexpected usage-only stream chunk"));
            }
            let mut chunk_has_usage = chunk_has_groq_usage;
            if let Some(usage) = object.get("usage").filter(|usage| !usage.is_null()) {
                self.record_usage(usage)?;
                chunk_has_usage = true;
            }
            if !chunk_has_usage {
                return Err(framing.invalid_call("usage-only chunk has no usage data"));
            }
            self.saw_usage_only_chunk = true;
            return Ok(());
        }
        if self.finished || choices.len() != 1 {
            return Err(
                framing.invalid_call("expected one choice and no choices after tool completion")
            );
        }
        let standard_usage = object.get("usage").filter(|usage| !usage.is_null());
        if !framing.terminal_choice_usage() && standard_usage.is_some() {
            return Err(framing.invalid_call("usage must arrive in a usage-only chunk"));
        }

        let choice = choices[0]
            .as_object()
            .ok_or_else(|| framing.invalid_call("invalid streamed choice"))?;
        if choice.get("index").and_then(Value::as_u64) != Some(0) {
            return Err(framing.invalid_call("unexpected streamed choice index"));
        }
        let delta = choice
            .get("delta")
            .and_then(Value::as_object)
            .ok_or_else(|| framing.invalid_call("missing streamed choice delta"))?;
        if delta
            .get("role")
            .filter(|role| !role.is_null())
            .is_some_and(|role| role.as_str() != Some("assistant"))
        {
            return Err(framing.invalid_call("tool call delta has a non-assistant role"));
        }
        if let Some(calls) = delta.get("tool_calls").filter(|calls| !calls.is_null()) {
            let calls = calls
                .as_array()
                .ok_or_else(|| framing.invalid_call("invalid streamed tool calls"))?;
            if calls.len() != 1 {
                return Err(framing.invalid_call("expected exactly one streamed tool call"));
            }
            self.push_call_delta(&calls[0])?;
        }

        let reason = choice
            .get("finish_reason")
            .filter(|reason| !reason.is_null());
        if let Some(reason) = reason {
            if reason.as_str() != Some("tool_calls") || self.finished || !self.saw_call {
                return Err(framing.invalid_call("stream did not finish with one tool call"));
            }
            if framing.terminal_choice_usage() {
                let usage = standard_usage.ok_or_else(|| {
                    framing.invalid_call("terminal DeepSeek choice has no usage data")
                })?;
                if !valid_deepseek_terminal_usage(usage) {
                    return Err(framing.invalid_json());
                }
                self.record_usage(usage)?;
            }
            self.finished = true;
        } else if framing.terminal_choice_usage() && standard_usage.is_some() {
            return Err(framing.invalid_call("DeepSeek usage arrived before the terminal choice"));
        }
        Ok(())
    }

    fn consume_groq_metadata(
        &mut self,
        chunk: &serde_json::Map<String, Value>,
    ) -> Result<bool, ModelError> {
        let framing = self.framing;
        let Some(metadata) = chunk.get("x_groq").filter(|value| !value.is_null()) else {
            return Ok(false);
        };
        let metadata = metadata.as_object().ok_or_else(|| framing.invalid_json())?;
        if metadata.get("error").is_some_and(|error| !error.is_null()) {
            return Err(framing.invalid_json());
        }
        let Some(usage) = metadata.get("usage").filter(|value| !value.is_null()) else {
            return Ok(false);
        };
        self.record_usage(usage)?;
        Ok(true)
    }

    fn record_usage(&mut self, usage: &Value) -> Result<(), ModelError> {
        let framing = self.framing;
        if !usage.is_object() {
            return Err(framing.invalid_json());
        }
        if self
            .usage
            .as_ref()
            .is_some_and(|previous| previous != usage)
        {
            return Err(framing.invalid_call("conflicting streamed usage metadata"));
        }
        self.usage = Some(usage.clone());
        Ok(())
    }

    pub(in crate::brain::providers) fn finish(self) -> Result<Vec<u8>, ModelError> {
        let framing = self.framing;
        if !self.done || !self.finished || !self.saw_call || !self.saw_function_type {
            return Err(framing.invalid_call("missing complete tool call or terminal marker"));
        }
        if self.name.is_empty() {
            return Err(framing.invalid_call("streamed tool call has no function name"));
        }
        let mut response = json!({
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "type": "function",
                        "function": {
                            "name": self.name,
                            "arguments": self.arguments,
                        }
                    }]
                }
            }]
        });
        let call = &mut response["choices"][0]["message"]["tool_calls"][0];
        if let Some(id) = self.call_id {
            call["id"] = Value::String(id);
        }
        if let Some(usage) = self.usage {
            response["usage"] = usage;
        }
        serde_json::to_vec(&response).map_err(|_| framing.invalid_json())
    }

    fn push_call_delta(&mut self, value: &Value) -> Result<(), ModelError> {
        let framing = self.framing;
        let call = value
            .as_object()
            .ok_or_else(|| framing.invalid_call("invalid streamed tool call"))?;
        if call.get("index").and_then(Value::as_u64) != Some(0) {
            return Err(framing.invalid_call("unexpected streamed tool call index"));
        }
        if let Some(id) = call.get("id").filter(|id| !id.is_null()) {
            let id = id
                .as_str()
                .ok_or_else(|| framing.invalid_call("invalid streamed tool call ID"))?;
            ToolCallId::parse(id)
                .map_err(|_| framing.invalid_call("invalid streamed tool call ID"))?;
            if self
                .call_id
                .as_deref()
                .is_some_and(|previous| previous != id)
            {
                return Err(framing.invalid_call("conflicting streamed tool call IDs"));
            }
            self.call_id = Some(id.to_owned());
        }
        if let Some(call_type) = call.get("type").filter(|call_type| !call_type.is_null()) {
            if call_type.as_str() != Some("function") {
                return Err(framing.invalid_call("unsupported streamed tool call type"));
            }
            self.saw_function_type = true;
        }

        if let Some(function) = call.get("function").filter(|function| !function.is_null()) {
            let function = function
                .as_object()
                .ok_or_else(|| framing.invalid_call("invalid streamed function details"))?;
            if let Some(name) = function.get("name").filter(|name| !name.is_null()) {
                let name = name
                    .as_str()
                    .ok_or_else(|| framing.invalid_call("invalid streamed function name"))?;
                self.name.push_str(name);
            }
            if let Some(arguments) = function
                .get("arguments")
                .filter(|arguments| !arguments.is_null())
            {
                let arguments = arguments
                    .as_str()
                    .ok_or_else(|| framing.invalid_call("invalid streamed function arguments"))?;
                if self.arguments.len().saturating_add(arguments.len())
                    > MAX_STREAMED_TOOL_ARGUMENT_BYTES
                {
                    return Err(ModelError::ProviderResponseTooLarge(framing.provider()));
                }
                self.arguments.push_str(arguments);
            }
        }
        self.saw_call = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{CompatibleStream, Framing};
    use crate::brain::limits::MAX_STREAMED_TOOL_ARGUMENT_BYTES;
    use crate::contracts::goal_turn::DecisionFailureCode;
    use crate::contracts::sse::SseFrame;
    use serde_json::{json, Value};

    fn frame(value: Value) -> SseFrame {
        SseFrame {
            event: None,
            data: value.to_string(),
        }
    }

    fn call_delta(id: Option<&str>, arguments: Value) -> Value {
        let mut call = json!({
            "index": 0,
            "type": "function",
            "function": {"name":"complete_task", "arguments":arguments}
        });
        if let Some(id) = id {
            call["id"] = Value::String(id.to_owned());
        }
        json!({"choices":[{"index":0,"delta":{"tool_calls":[call]},"finish_reason":null}]})
    }

    fn finish_delta() -> Value {
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]})
    }

    fn failure_code(error: crate::brain::ModelError) -> DecisionFailureCode {
        error
            .decision_failure_code()
            .expect("stream errors have stable decision codes")
    }

    #[test]
    fn malformed_payload_and_provider_error_map_to_invalid_provider_response() {
        let mut malformed = CompatibleStream::default();
        let error = malformed
            .push(SseFrame {
                event: None,
                data: "not-json".to_owned(),
            })
            .expect_err("malformed JSON is rejected");
        assert_eq!(
            failure_code(error),
            DecisionFailureCode::InvalidProviderResponse
        );

        let mut provider_error = CompatibleStream::default();
        let error = provider_error
            .push(frame(
                json!({"error":{"message":"private provider detail"}}),
            ))
            .expect_err("provider error object is rejected");
        assert_eq!(
            failure_code(error),
            DecisionFailureCode::InvalidProviderResponse
        );

        let mut late_provider_error = CompatibleStream::default();
        late_provider_error
            .push(frame(call_delta(None, json!("{}"))))
            .expect("tool call accepted");
        late_provider_error
            .push(frame(finish_delta()))
            .expect("terminal finish accepted");
        let error = late_provider_error
            .push(frame(json!({"error":{"message":"late provider error"}})))
            .expect_err("provider error after finish is rejected");
        assert_eq!(
            failure_code(error),
            DecisionFailureCode::InvalidProviderResponse
        );

        let mut groq_stream_error = CompatibleStream::default();
        let mut complete_looking_call = call_delta(None, json!("{}"));
        complete_looking_call["choices"][0]["finish_reason"] = json!("tool_calls");
        complete_looking_call["x_groq"] = json!({"error":"stream stopped early"});
        let error = groq_stream_error
            .push(frame(complete_looking_call))
            .expect_err("Groq stream error rejects an otherwise complete-looking call");
        assert_eq!(
            failure_code(error),
            DecisionFailureCode::InvalidProviderResponse
        );

        let mut named = CompatibleStream::default();
        let error = named
            .push(SseFrame {
                event: Some("message".to_owned()),
                data: json!({"choices":[]}).to_string(),
            })
            .expect_err("named SSE event is rejected");
        assert_eq!(
            failure_code(error),
            DecisionFailureCode::InvalidProviderResponse
        );
    }

    #[test]
    fn invalid_indexes_multiple_calls_and_conflicting_ids_map_to_invalid_model_output() {
        let mut wrong_choice = CompatibleStream::default();
        let error = wrong_choice
            .push(frame(json!({
                "choices":[{"index":1,"delta":{},"finish_reason":null}]
            })))
            .expect_err("wrong choice index is rejected");
        assert_eq!(failure_code(error), DecisionFailureCode::InvalidModelOutput);

        let mut wrong_role = call_delta(None, json!("{}"));
        wrong_role["choices"][0]["delta"]["role"] = json!("user");
        let error = CompatibleStream::default()
            .push(frame(wrong_role))
            .expect_err("non-assistant tool-call role is rejected before normalization");
        assert_eq!(failure_code(error), DecisionFailureCode::InvalidModelOutput);

        let mut multiple_choices = CompatibleStream::default();
        let error = multiple_choices
            .push(frame(json!({
                "choices":[
                    {"index":0,"delta":{},"finish_reason":null},
                    {"index":1,"delta":{},"finish_reason":null}
                ]
            })))
            .expect_err("multiple choices are rejected");
        assert_eq!(failure_code(error), DecisionFailureCode::InvalidModelOutput);

        let mut multiple_calls = CompatibleStream::default();
        let single = call_delta(None, json!("{}"))["choices"][0]["delta"]["tool_calls"][0].clone();
        let error = multiple_calls
            .push(frame(json!({
                "choices":[{"index":0,"delta":{"tool_calls":[single.clone(),single]},"finish_reason":null}]
            })))
            .expect_err("multiple calls are rejected");
        assert_eq!(failure_code(error), DecisionFailureCode::InvalidModelOutput);

        let mut wrong_finish = CompatibleStream::default();
        wrong_finish
            .push(frame(call_delta(None, json!("{}"))))
            .expect("tool call accepted");
        let error = wrong_finish
            .push(frame(json!({
                "choices":[{"index":0,"delta":{},"finish_reason":"stop"}]
            })))
            .expect_err("non-tool finish reason is rejected");
        assert_eq!(failure_code(error), DecisionFailureCode::InvalidModelOutput);

        let mut wrong_call_index = CompatibleStream::default();
        let mut call =
            call_delta(None, json!("{}"))["choices"][0]["delta"]["tool_calls"][0].clone();
        call["index"] = json!(1);
        let error = wrong_call_index
            .push(frame(json!({
                "choices":[{"index":0,"delta":{"tool_calls":[call]},"finish_reason":null}]
            })))
            .expect_err("wrong call index is rejected");
        assert_eq!(failure_code(error), DecisionFailureCode::InvalidModelOutput);

        let mut conflicting_id = CompatibleStream::default();
        conflicting_id
            .push(frame(call_delta(Some("call_first"), json!("{}"))))
            .expect("first call delta accepted");
        let error = conflicting_id
            .push(frame(call_delta(Some("call_other"), json!(""))))
            .expect_err("conflicting IDs are rejected");
        assert_eq!(failure_code(error), DecisionFailureCode::InvalidModelOutput);
    }

    #[test]
    fn missing_done_and_data_after_done_map_to_invalid_model_output() {
        let mut missing_done = CompatibleStream::default();
        missing_done
            .push(frame(call_delta(None, json!("{}"))))
            .expect("tool call accepted");
        missing_done
            .push(frame(finish_delta()))
            .expect("terminal finish accepted");
        assert_eq!(
            failure_code(missing_done.finish().expect_err("missing DONE rejected")),
            DecisionFailureCode::InvalidModelOutput
        );

        let mut after_done = CompatibleStream::default();
        after_done
            .push(frame(call_delta(None, json!("{}"))))
            .expect("tool call accepted");
        after_done
            .push(frame(finish_delta()))
            .expect("terminal finish accepted");
        after_done
            .push(SseFrame {
                event: None,
                data: "[DONE]".to_owned(),
            })
            .expect("DONE accepted");
        let error = after_done
            .push(frame(json!({"choices":[]})))
            .expect_err("data after DONE rejected");
        assert_eq!(failure_code(error), DecisionFailureCode::InvalidModelOutput);

        let mut malformed_after_done = CompatibleStream::default();
        malformed_after_done
            .push(frame(call_delta(None, json!("{}"))))
            .expect("tool call accepted");
        malformed_after_done
            .push(frame(finish_delta()))
            .expect("terminal finish accepted");
        malformed_after_done
            .push(SseFrame {
                event: None,
                data: "[DONE]".to_owned(),
            })
            .expect("DONE accepted");
        let error = malformed_after_done
            .push(SseFrame {
                event: None,
                data: "not-json".to_owned(),
            })
            .expect_err("malformed data after DONE rejected");
        assert_eq!(
            failure_code(error),
            DecisionFailureCode::InvalidProviderResponse
        );

        let mut provider_error_after_done = CompatibleStream::default();
        provider_error_after_done
            .push(frame(call_delta(None, json!("{}"))))
            .expect("tool call accepted");
        provider_error_after_done
            .push(frame(finish_delta()))
            .expect("terminal finish accepted");
        provider_error_after_done
            .push(SseFrame {
                event: None,
                data: "[DONE]".to_owned(),
            })
            .expect("DONE accepted");
        let error = provider_error_after_done
            .push(frame(json!({"error":{"message":"late provider error"}})))
            .expect_err("provider error after DONE rejected");
        assert_eq!(
            failure_code(error),
            DecisionFailureCode::InvalidProviderResponse
        );
    }

    #[test]
    fn repeated_identical_call_metadata_and_argument_fragments_are_preserved() {
        let mut stream = CompatibleStream::default();
        stream
            .push(frame(call_delta(
                Some("call_repeat"),
                json!("{\"result\":"),
            )))
            .expect("first fragment accepted");
        let mut second = call_delta(Some("call_repeat"), json!("\"done\"}"));
        second["choices"][0]["delta"]["tool_calls"][0]["function"]
            .as_object_mut()
            .unwrap()
            .remove("name");
        stream
            .push(frame(second))
            .expect("identical ID and type repeats accepted");
        stream
            .push(frame(finish_delta()))
            .expect("tool finish accepted");
        stream
            .push(SseFrame {
                event: None,
                data: "[DONE]".to_owned(),
            })
            .expect("DONE accepted");

        let response = stream.finish().expect("complete response synthesized");
        let response: Value = serde_json::from_slice(&response).expect("decode synthetic response");
        assert_eq!(
            response["choices"][0]["message"]["tool_calls"][0]["id"],
            "call_repeat"
        );
        assert_eq!(
            response["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
            "{\"result\":\"done\"}"
        );
    }

    #[test]
    fn null_optional_call_fragment_fields_are_absent() {
        let mut stream = CompatibleStream::default();
        stream
            .push(frame(json!({
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_nullable",
                            "type": null,
                            "function": {"name": "complete_task", "arguments": "{\"result\":"}
                        }]
                    },
                    "finish_reason": null
                }]
            })))
            .expect("first fragment accepted");
        stream
            .push(frame(json!({
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": null,
                            "type": null,
                            "function": null
                        }]
                    },
                    "finish_reason": null
                }]
            })))
            .expect("null function object is absent");
        stream
            .push(frame(json!({
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": null,
                            "type": null,
                            "function": {"name": null, "arguments": null}
                        }]
                    },
                    "finish_reason": null
                }]
            })))
            .expect("null optional fragment fields are absent");
        stream
            .push(frame(json!({
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "type": "function",
                            "function": {"name": null, "arguments": "\"done\"}"}
                        }]
                    },
                    "finish_reason": null
                }]
            })))
            .expect("remaining argument fragment accepted");
        stream
            .push(frame(finish_delta()))
            .expect("tool finish accepted");
        stream
            .push(SseFrame {
                event: None,
                data: "[DONE]".to_owned(),
            })
            .expect("DONE accepted");

        let response = stream.finish().expect("complete response synthesized");
        let response: Value = serde_json::from_slice(&response).expect("decode response");
        assert_eq!(
            response["choices"][0]["message"]["tool_calls"][0]["id"],
            "call_nullable"
        );
        assert_eq!(
            response["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
            "complete_task"
        );
        assert_eq!(
            response["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
            "{\"result\":\"done\"}"
        );
    }

    #[test]
    fn malformed_call_metadata_and_usage_timing_map_to_invalid_model_output() {
        let mut wrong_type = call_delta(None, json!("{}"));
        wrong_type["choices"][0]["delta"]["tool_calls"][0]["type"] = json!("custom");
        let mut stream = CompatibleStream::default();
        let error = stream
            .push(frame(wrong_type))
            .expect_err("non-function call type is rejected");
        assert_eq!(failure_code(error), DecisionFailureCode::InvalidModelOutput);

        let mut non_string_arguments = call_delta(None, json!("{}"));
        non_string_arguments["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"] =
            json!({"result":"done"});
        let mut stream = CompatibleStream::default();
        let error = stream
            .push(frame(non_string_arguments))
            .expect_err("non-string argument fragment is rejected");
        assert_eq!(failure_code(error), DecisionFailureCode::InvalidModelOutput);

        let mut stream = CompatibleStream::default();
        let error = stream
            .push(frame(json!({"choices":[],"usage":{"total_tokens":1}})))
            .expect_err("usage before tool completion is rejected");
        assert_eq!(failure_code(error), DecisionFailureCode::InvalidModelOutput);
    }

    #[test]
    fn groq_assembler_rejects_deepseek_terminal_choice_with_top_level_usage() {
        let mut stream = CompatibleStream::default();
        stream
            .push(frame(call_delta(Some("call_example"), json!("{}"))))
            .expect("complete indexed call is accepted");

        // DeepSeek documents placing standard usage on the final choice, not a
        // separate chunk. This documents why routing it through Groq is unsafe.
        let mut terminal = finish_delta();
        terminal["usage"] = json!({
            "prompt_tokens": 3,
            "completion_tokens": 2,
            "total_tokens": 5
        });
        let error = stream
            .push(frame(terminal))
            .expect_err("Groq assembler rejects top-level usage on the terminal choice");
        assert_eq!(failure_code(error), DecisionFailureCode::InvalidModelOutput);
    }

    fn deepseek_terminal(usage: Value) -> Value {
        let mut terminal = finish_delta();
        terminal["usage"] = usage;
        terminal
    }

    #[test]
    fn offline_deepseek_framing_preserves_terminal_usage_and_validates_the_call() {
        use crate::agent_loop::WorkspaceAction;
        use crate::brain::parse_compatible_chat_response_with_metadata;
        use crate::brain::AdvertisedToolNames;

        let mut stream = CompatibleStream::deepseek();
        stream
            .push(frame(call_delta(
                Some("call_example"),
                json!("{\"result\":"),
            )))
            .unwrap();
        stream
            .push(frame(json!({
                "choices": [{"index": 0, "delta": {
                    "reasoning_content": "not part of the normalized response",
                    "tool_calls": [{"index": 0, "function": {"arguments": "\"done\"}"}}]
                }, "finish_reason": null}],
                "usage": null
            })))
            .unwrap();
        let usage = json!({"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5});
        stream
            .push(frame(deepseek_terminal(usage.clone())))
            .unwrap();
        stream
            .push(SseFrame {
                event: None,
                data: "[DONE]".to_owned(),
            })
            .unwrap();
        let response = stream.finish().unwrap();
        let normalized: Value = serde_json::from_slice(&response).unwrap();
        assert_eq!(normalized["usage"], usage);
        assert_eq!(
            normalized["choices"][0]["message"]["tool_calls"][0]["id"],
            "call_example"
        );
        assert!(!String::from_utf8_lossy(&response).contains("not part of the normalized response"));
        let selection = parse_compatible_chat_response_with_metadata(
            &response,
            Framing::DeepSeek.provider(),
            &AdvertisedToolNames::all_builtins(),
        )
        .unwrap();
        assert_eq!(
            selection.action,
            WorkspaceAction::Complete {
                result: "done".to_owned()
            }
        );
    }

    #[test]
    fn offline_deepseek_framing_rejects_early_missing_or_invalid_terminal_usage() {
        let mut early = call_delta(None, json!("{}"));
        early["usage"] = json!({"total_tokens": 5});
        let valid_usage = json!({"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5});
        let mut interrupted = deepseek_terminal(valid_usage.clone());
        interrupted["choices"][0]["finish_reason"] = json!("length");
        for invalid in [
            early,
            deepseek_terminal(Value::Null),
            deepseek_terminal(json!("bad usage")),
            json!({"choices": [], "usage": {"total_tokens": 5}}),
            interrupted,
        ] {
            let mut stream = CompatibleStream::deepseek();
            stream.push(frame(call_delta(None, json!("{}")))).unwrap();
            let err = stream
                .push(frame(invalid))
                .expect_err("invalid DeepSeek frame");
            assert!(matches!(
                err,
                crate::brain::ModelError::ProviderInvalidToolCall(provider, _)
                | crate::brain::ModelError::ProviderInvalidJson(provider)
                if provider == Framing::DeepSeek.provider()
            ));
            assert!(stream.finish().is_err());
        }

        let mut truncated = CompatibleStream::deepseek();
        truncated
            .push(frame(call_delta(None, json!("{}"))))
            .unwrap();
        truncated
            .push(frame(deepseek_terminal(valid_usage)))
            .unwrap();
        assert!(truncated.finish().is_err(), "[DONE] is still required");
    }

    #[test]
    fn deepseek_rejects_bad_terminal_token_counts_and_accepts_valid_optional_details() {
        for usage in [
            json!({}),
            json!({"prompt_tokens": 3, "completion_tokens": 2}),
            json!({"prompt_tokens": "3", "completion_tokens": 2, "total_tokens": 5}),
            json!({"prompt_tokens": -3, "completion_tokens": 5, "total_tokens": 2}),
            json!({"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 6}),
            json!({"prompt_tokens": u64::MAX, "completion_tokens": 1, "total_tokens": 0}),
        ] {
            let mut stream = CompatibleStream::deepseek();
            stream.push(frame(call_delta(None, json!("{}")))).unwrap();
            let error = stream
                .push(frame(deepseek_terminal(usage)))
                .expect_err("invalid terminal token counts");
            assert_eq!(
                failure_code(error),
                DecisionFailureCode::InvalidProviderResponse
            );
            assert!(stream.finish().is_err());
        }
        let usage = json!({
            "prompt_tokens": 0,
            "completion_tokens": 2,
            "total_tokens": 2,
            "prompt_tokens_details": {"cached_tokens": 0}
        });
        let mut stream = CompatibleStream::deepseek();
        stream.push(frame(call_delta(None, json!("{}")))).unwrap();
        stream
            .push(frame(deepseek_terminal(usage.clone())))
            .unwrap();
        stream
            .push(SseFrame {
                event: None,
                data: "[DONE]".to_owned(),
            })
            .unwrap();
        let response: Value = serde_json::from_slice(&stream.finish().unwrap()).unwrap();
        assert_eq!(response["usage"], usage);
    }

    #[test]
    fn null_tool_calls_are_absent_on_role_only_and_terminal_chunks() {
        let mut stream = CompatibleStream::default();
        stream
            .push(frame(json!({
                "choices": [{
                    "index": 0,
                    "delta": {"role": "assistant", "tool_calls": null},
                    "finish_reason": null
                }]
            })))
            .expect("role-only chunk with null tool calls is accepted");
        stream
            .push(frame(call_delta(None, json!("{}"))))
            .expect("complete call is accepted");
        stream
            .push(frame(json!({
                "choices": [{
                    "index": 0,
                    "delta": {"tool_calls": null},
                    "finish_reason": "tool_calls"
                }]
            })))
            .expect("terminal chunk with null tool calls is accepted");
        stream
            .push(SseFrame {
                event: None,
                data: "[DONE]".to_owned(),
            })
            .expect("DONE accepted");

        let response = stream.finish().expect("complete response synthesized");
        let response: Value = serde_json::from_slice(&response).expect("decode response");
        assert_eq!(
            response["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
            "complete_task"
        );
    }

    #[test]
    fn null_standard_usage_does_not_hide_nested_usage_on_usage_only_chunks() {
        let mut stream = CompatibleStream::default();
        stream
            .push(frame(call_delta(None, json!("{}"))))
            .expect("tool call accepted");
        stream
            .push(frame(finish_delta()))
            .expect("tool finish accepted");
        stream
            .push(frame(json!({
                "choices": [],
                "usage": null,
                "x_groq": {
                    "usage": {
                        "prompt_tokens": 321,
                        "completion_tokens": 29,
                        "total_tokens": 350
                    }
                }
            })))
            .expect("null standard usage is absent when nested Groq usage exists");
        stream
            .push(SseFrame {
                event: None,
                data: "[DONE]".to_owned(),
            })
            .expect("DONE accepted");

        let response = stream.finish().expect("complete response synthesized");
        let response: Value = serde_json::from_slice(&response).expect("decode response");
        assert_eq!(
            response["usage"],
            json!({
                "prompt_tokens": 321,
                "completion_tokens": 29,
                "total_tokens": 350
            })
        );
    }

    #[test]
    fn oversized_arguments_map_to_response_too_large() {
        let mut stream = CompatibleStream::default();
        let error = stream
            .push(frame(call_delta(
                None,
                Value::String("x".repeat(MAX_STREAMED_TOOL_ARGUMENT_BYTES + 1)),
            )))
            .expect_err("oversized arguments rejected");
        assert_eq!(failure_code(error), DecisionFailureCode::ResponseTooLarge);
    }
}
