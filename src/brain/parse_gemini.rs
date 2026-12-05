//! Parsing of Gemini generateContent payloads.

use crate::contracts::goal_turn::{DecisionSelection, WorkspaceAction};
use serde_json::{Map, Value};

use super::action::*;
use super::errors::*;
use super::providers::*;
use super::tool_set::AdvertisedToolNames;

// A provider-declared failure takes precedence over candidate content in
// both the ordinary response and each streaming frame.
pub(crate) fn gemini_response_object(response: &Value) -> Result<&Map<String, Value>, ModelError> {
    let provider = ModelProvider::Gemini;
    let object = response
        .as_object()
        .ok_or(ModelError::ProviderInvalidToolCall(
            provider,
            "Gemini response is not an object",
        ))?;
    if object.contains_key("error") {
        return Err(ModelError::ProviderInvalidToolCall(
            provider,
            "provider reported a Gemini response error",
        ));
    }
    if response.pointer("/promptFeedback/blockReason").is_some() {
        return Err(ModelError::ProviderInvalidToolCall(
            provider,
            "provider blocked the Gemini prompt",
        ));
    }
    Ok(object)
}

/// GenerateContent decisions require complete, non-continuing arguments.
pub(crate) fn gemini_has_partial_call_fields(call: &Value) -> bool {
    call.get("partialArgs").is_some() || call.get("willContinue").is_some()
}

#[allow(dead_code)] // action-only compatibility wrapper retained for internal callers
pub(crate) fn parse_gemini_response(
    response: &[u8],
    advertised_tools: &AdvertisedToolNames,
) -> Result<WorkspaceAction, ModelError> {
    parse_gemini_response_with_metadata(response, advertised_tools)
        .map(|selection| selection.action)
}

pub(crate) fn parse_gemini_response_with_metadata(
    response: &[u8],
    advertised_tools: &AdvertisedToolNames,
) -> Result<DecisionSelection, ModelError> {
    let provider = ModelProvider::Gemini;
    let response: Value =
        serde_json::from_slice(response).map_err(|_| ModelError::ProviderInvalidJson(provider))?;
    let candidates = gemini_response_object(&response)?
        .get("candidates")
        .and_then(Value::as_array)
        .ok_or(ModelError::ProviderInvalidToolCall(
            provider,
            "missing response candidates",
        ))?;
    let mut calls = Vec::new();
    for candidate in candidates {
        if let Some(finish_reason) = candidate.get("finishReason") {
            match finish_reason.as_str() {
                Some("STOP") => {}
                Some("MALFORMED_FUNCTION_CALL") => {
                    return Err(ModelError::ProviderInvalidToolCall(
                        provider,
                        "provider reported a malformed function call",
                    ));
                }
                Some(_) => {
                    return Err(ModelError::ProviderInvalidToolCall(
                        provider,
                        "provider did not finish the response candidate normally",
                    ));
                }
                None => {
                    return Err(ModelError::ProviderInvalidToolCall(
                        provider,
                        "response candidate has a malformed finish reason",
                    ));
                }
            }
        }
        let content = candidate.get("content").and_then(Value::as_object).ok_or(
            ModelError::ProviderInvalidToolCall(
                provider,
                "response candidate has malformed content",
            ),
        )?;
        if let Some(role) = content.get("role") {
            if role.as_str() != Some("model") {
                return Err(ModelError::ProviderInvalidToolCall(
                    provider,
                    "response candidate has an unsupported content role",
                ));
            }
        }
        let parts = content.get("parts").and_then(Value::as_array).ok_or(
            ModelError::ProviderInvalidToolCall(
                provider,
                "response candidate has malformed content parts",
            ),
        )?;
        for part in parts {
            if !part.is_object() {
                return Err(ModelError::ProviderInvalidToolCall(
                    provider,
                    "response candidate has a malformed content part",
                ));
            }
            if let Some(call) = part.get("functionCall") {
                if !call.is_object() {
                    return Err(ModelError::ProviderInvalidToolCall(
                        provider,
                        "function call is malformed",
                    ));
                }
                if gemini_has_partial_call_fields(call) {
                    return Err(ModelError::ProviderInvalidToolCall(
                        provider,
                        "provider returned an unsupported partial function call",
                    ));
                }
                calls.push(call);
            }
        }
    }
    if calls.len() != 1 {
        return Err(ModelError::ProviderInvalidToolCall(
            provider,
            "expected exactly one function call",
        ));
    }
    let call = calls.first().ok_or(ModelError::ProviderInvalidToolCall(
        provider,
        "expected exactly one function call",
    ))?;
    let name =
        call.get("name")
            .and_then(Value::as_str)
            .ok_or(ModelError::ProviderInvalidToolCall(
                provider,
                "function call has no name",
            ))?;
    let arguments = call.get("args").ok_or(ModelError::ProviderInvalidToolCall(
        provider,
        "function call has no arguments",
    ))?;
    let tool_call_id = parse_tool_call_id(call.get("id"), Some(provider))?;
    let action = action_from_provider_call(provider, name, arguments, advertised_tools)?;
    Ok(DecisionSelection {
        action,
        tool_call_id,
    })
}
