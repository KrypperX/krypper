//! Parsing of native, plan and OpenAI Responses payloads.

use crate::contracts::goal_turn::{DecisionSelection, WorkspaceAction};
use crate::contracts::tool_call_id::ToolCallId;
use serde_json::Value;

use super::action::*;
use super::dto::*;
use super::errors::*;
use super::plan::*;
use super::providers::*;
use super::tool_set::AdvertisedToolNames;

#[allow(dead_code)] // action-only compatibility wrapper retained for internal callers
pub(crate) fn parse_model_response(
    response: &[u8],
    advertised_tools: &AdvertisedToolNames,
) -> Result<WorkspaceAction, ModelError> {
    parse_model_response_with_metadata(response, advertised_tools).map(|selection| selection.action)
}

pub(crate) fn parse_model_response_with_metadata(
    response: &[u8],
    advertised_tools: &AdvertisedToolNames,
) -> Result<DecisionSelection, ModelError> {
    parse_ollama_decision(response, advertised_tools).map(|(selection, _)| selection)
}

pub(super) fn ollama_token_usage(
    prompt_count: Option<&Value>,
    completion_count: Option<&Value>,
) -> Option<ModelTokenUsage> {
    let prompt_tokens = prompt_count.and_then(Value::as_u64);
    let completion_tokens = completion_count.and_then(Value::as_u64);
    (prompt_tokens.is_some() || completion_tokens.is_some()).then_some(ModelTokenUsage {
        prompt_tokens,
        completion_tokens,
        ..ModelTokenUsage::default()
    })
}

pub(super) fn parse_ollama_decision(
    response: &[u8],
    advertised_tools: &AdvertisedToolNames,
) -> Result<(DecisionSelection, Option<ModelTokenUsage>), ModelError> {
    let response: OllamaChatResponse =
        serde_json::from_slice(response).map_err(|_| ModelError::InvalidJson)?;
    if response.reports_unsuccessful_completion() {
        return Err(ModelError::InvalidToolCall(
            "Ollama response did not complete successfully",
        ));
    }
    let usage = if response.done == Some(true) {
        ollama_token_usage(
            response.prompt_eval_count.as_ref(),
            response.eval_count.as_ref(),
        )
    } else {
        None
    };
    let message = response
        .message
        .ok_or(ModelError::InvalidToolCall("missing assistant message"))?;
    if message.role != OllamaMessageRole::Assistant {
        return Err(ModelError::InvalidToolCall(
            "tool calls must come from an assistant message",
        ));
    }
    let calls = message.tool_calls;
    if calls.len() != 1 {
        return Err(ModelError::InvalidToolCall(
            "expected exactly one tool call",
        ));
    }
    let call = calls.into_iter().next().ok_or(ModelError::InvalidToolCall(
        "expected exactly one tool call",
    ))?;
    let tool_call_id = parse_ollama_tool_call_id(call.id.as_deref())?;
    let action = action_from_call(
        &call.function.name,
        &call.function.arguments,
        advertised_tools,
    )?;
    Ok((
        DecisionSelection {
            action,
            tool_call_id,
        },
        usage,
    ))
}

pub(crate) fn parse_model_plan_response(
    response: &[u8],
    maximum_operations: usize,
    advertised_tools: &AdvertisedToolNames,
) -> Result<WorkspacePlan, WorkspacePlanError> {
    let response: OllamaChatResponse =
        serde_json::from_slice(response).map_err(|_| WorkspacePlanError::InvalidResponse)?;
    if response.reports_unsuccessful_completion() {
        return Err(WorkspacePlanError::InvalidResponse);
    }
    let message = response
        .message
        .ok_or(WorkspacePlanError::InvalidResponse)?;
    if message.role != OllamaMessageRole::Assistant {
        return Err(WorkspacePlanError::InvalidResponse);
    }
    if message.tool_calls.is_empty() {
        return Err(WorkspacePlanError::EmptyPlan);
    }
    if message.tool_calls.len() > maximum_operations {
        return Err(WorkspacePlanError::TooManyOperations {
            maximum: maximum_operations,
        });
    }

    let selections = message
        .tool_calls
        .into_iter()
        .map(|call| {
            let tool_call_id =
                parse_ollama_tool_call_id(call.id.as_deref()).map_err(|error| match error {
                    ModelError::InvalidToolCall("invalid provider tool call ID") => {
                        WorkspacePlanError::InvalidResponse
                    }
                    _ => WorkspacePlanError::InvalidResponse,
                })?;
            let action = action_from_call(
                &call.function.name,
                &call.function.arguments,
                advertised_tools,
            )
            .map_err(|error| match error {
                ModelError::UnsupportedTool { .. } | ModelError::InvalidToolCall(_) => {
                    WorkspacePlanError::UnsupportedOperation
                }
                ModelError::InvalidArguments(_) => WorkspacePlanError::InvalidOperation,
                _ => WorkspacePlanError::InvalidResponse,
            })?;
            Ok(DecisionSelection {
                action,
                tool_call_id,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    WorkspacePlan::try_from_selections(selections, maximum_operations)
}

fn parse_ollama_tool_call_id(id: Option<&str>) -> Result<Option<ToolCallId>, ModelError> {
    id.map(|id| validate_tool_call_id(id, None)).transpose()
}

#[allow(dead_code)] // action-only compatibility wrapper retained for internal callers
pub(crate) fn parse_responses_response(
    response: &[u8],
    provider: ModelProvider,
    advertised_tools: &AdvertisedToolNames,
) -> Result<WorkspaceAction, ModelError> {
    parse_responses_response_with_metadata(response, provider, advertised_tools)
        .map(|selection| selection.action)
}

pub(crate) fn parse_responses_response_with_metadata(
    response: &[u8],
    provider: ModelProvider,
    advertised_tools: &AdvertisedToolNames,
) -> Result<DecisionSelection, ModelError> {
    parse_responses_decision(response, provider, advertised_tools).map(|(selection, _)| selection)
}

pub(in crate::brain) fn parse_responses_decision(
    response: &[u8],
    provider: ModelProvider,
    advertised_tools: &AdvertisedToolNames,
) -> Result<(DecisionSelection, Option<ModelTokenUsage>), ModelError> {
    let response: Value =
        serde_json::from_slice(response).map_err(|_| ModelError::ProviderInvalidJson(provider))?;
    if response.get("choices").is_some() {
        return Err(ModelError::ProviderInvalidToolCall(
            provider,
            "Responses output must not contain chat completion choices",
        ));
    }
    if ["error", "incomplete_details"]
        .iter()
        .any(|field| response.get(field).is_some_and(|value| !value.is_null()))
    {
        return Err(ModelError::ProviderInvalidToolCall(
            provider,
            "provider reported a failed or incomplete response",
        ));
    }
    if response.get("status").and_then(Value::as_str) != Some("completed") {
        return Err(ModelError::ProviderInvalidToolCall(
            provider,
            "response did not complete",
        ));
    }
    let output = response.get("output").and_then(Value::as_array).ok_or(
        ModelError::ProviderInvalidToolCall(provider, "missing response output"),
    )?;
    if output.iter().any(|item| {
        item.get("type").and_then(Value::as_str).is_none_or(|kind| {
            !matches!(kind, "message" | "reasoning" | "function_call") && !kind.ends_with("_call")
        })
    }) {
        return Err(ModelError::ProviderInvalidToolCall(
            provider,
            "response contains a malformed or unsupported output item",
        ));
    }
    let calls = output
        .iter()
        .filter(|item| {
            item.get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind.ends_with("_call"))
        })
        .collect::<Vec<_>>();
    if calls.len() != 1 {
        return Err(ModelError::ProviderInvalidToolCall(
            provider,
            "expected exactly one tool call",
        ));
    }
    let call = calls.first().ok_or(ModelError::ProviderInvalidToolCall(
        provider,
        "expected exactly one tool call",
    ))?;
    if call.get("type").and_then(Value::as_str) != Some("function_call") {
        return Err(ModelError::ProviderInvalidToolCall(
            provider,
            "response used an unsupported tool call type",
        ));
    }
    let name =
        call.get("name")
            .and_then(Value::as_str)
            .ok_or(ModelError::ProviderInvalidToolCall(
                provider,
                "tool call has no function name",
            ))?;
    let arguments = call.get("arguments").and_then(Value::as_str).ok_or(
        ModelError::ProviderInvalidToolCall(provider, "tool call arguments are not JSON text"),
    )?;
    let arguments: Value = serde_json::from_str(arguments).map_err(|_| {
        ModelError::ProviderInvalidToolCall(provider, "tool arguments are invalid JSON")
    })?;
    let tool_call_id = parse_tool_call_id(call.get("call_id"), Some(provider))?;
    let action = action_from_provider_call(provider, name, &arguments, advertised_tools)?;
    let usage = (provider == ModelProvider::OpenAi)
        .then(|| responses_token_usage(&response))
        .flatten();
    Ok((
        DecisionSelection {
            action,
            tool_call_id,
        },
        usage,
    ))
}

/// Preserve reported counts only. Null and absent are unknown, not zero.
pub(in crate::brain) fn responses_token_usage(response: &Value) -> Option<ModelTokenUsage> {
    if ["error", "incomplete_details"]
        .iter()
        .any(|field| response.get(field).is_some_and(|value| !value.is_null()))
    {
        return None;
    }
    let usage = response.get("usage")?;
    let count = |object: &Value, name| object.get(name).and_then(Value::as_u64);
    let usage = ModelTokenUsage {
        prompt_tokens: count(usage, "input_tokens"),
        completion_tokens: count(usage, "output_tokens"),
        total_tokens: count(usage, "total_tokens"),
        cached_prompt_tokens: count(&usage["input_tokens_details"], "cached_tokens"),
        reasoning_completion_tokens: count(&usage["output_tokens_details"], "reasoning_tokens"),
    };
    if let Some(total) = usage.total_tokens {
        let consistent = match (usage.prompt_tokens, usage.completion_tokens) {
            (Some(input), Some(output)) => input.checked_add(output) == Some(total),
            (input, output) => {
                // A subset bounds its missing parent but is never added twice.
                let min_input = input.or(usage.cached_prompt_tokens).unwrap_or(0);
                let min_output = output.or(usage.reasoning_completion_tokens).unwrap_or(0);
                min_input
                    .checked_add(min_output)
                    .is_some_and(|min| min <= total)
            }
        };
        if !consistent {
            return None;
        }
    }
    if usage
        .cached_prompt_tokens
        .zip(usage.prompt_tokens)
        .is_some_and(|(cache, input)| cache > input)
        || usage
            .reasoning_completion_tokens
            .zip(usage.completion_tokens)
            .is_some_and(|(reasoning, output)| reasoning > output)
    {
        return None;
    }
    (usage != ModelTokenUsage::default()).then_some(usage)
}
