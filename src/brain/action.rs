//! Translation of provider tool calls into workspace actions.

use crate::contracts::goal_turn::{DecisionFailureCode, WorkspaceAction};
use crate::contracts::tool_call_id::ToolCallId;
use serde_json::{Map, Value};
use std::path::PathBuf;

use super::errors::*;
use super::providers::*;
use super::tool_set::AdvertisedToolNames;

mod call;

pub(crate) fn action_from_provider_call(
    provider: ModelProvider,
    name: &str,
    arguments: &Value,
    advertised_tools: &AdvertisedToolNames,
) -> Result<WorkspaceAction, ModelError> {
    action_from_call(name, arguments, advertised_tools).map_err(|error| match error {
        ModelError::InvalidToolCall(message) => {
            ModelError::ProviderInvalidToolCall(provider, message)
        }
        ModelError::UnsupportedTool { name, arguments } => ModelError::ProviderUnsupportedTool {
            provider,
            name,
            arguments,
        },
        ModelError::InvalidArguments(message) => {
            ModelError::ProviderInvalidArguments(provider, message)
        }
        other => other,
    })
}

pub(crate) use self::call::action_from_call;

/// Parses an optional provider call ID without accepting malformed present values.
pub(crate) fn parse_tool_call_id(
    value: Option<&Value>,
    provider: Option<ModelProvider>,
) -> Result<Option<ToolCallId>, ModelError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let Some(value) = value.as_str() else {
        return Err(invalid_tool_call_id(provider));
    };
    validate_tool_call_id(value, provider).map(Some)
}

pub(crate) fn validate_tool_call_id(
    value: &str,
    provider: Option<ModelProvider>,
) -> Result<ToolCallId, ModelError> {
    ToolCallId::parse(value).map_err(|_| invalid_tool_call_id(provider))
}

fn invalid_tool_call_id(provider: Option<ModelProvider>) -> ModelError {
    provider.map_or(
        ModelError::InvalidToolCall("invalid provider tool call ID"),
        |provider| ModelError::ProviderInvalidToolCall(provider, "invalid provider tool call ID"),
    )
}

/// Map a provider decision error back to the bounded action vocabulary.
///
/// Unsupported tool calls keep their host-requested name and JSON arguments so
/// the Harness can apply its own registry and capability checks. All other
/// failures remain ordinary failed actions.
pub(crate) fn action_from_error(error: ModelError) -> WorkspaceAction {
    match error {
        ModelError::UnsupportedTool { name, arguments }
        | ModelError::ProviderUnsupportedTool {
            name, arguments, ..
        } => WorkspaceAction::Extension { name, arguments },
        error => {
            let status = match &error {
                ModelError::HttpStatus(status) | ModelError::ProviderHttpStatus(_, status) => {
                    Some(*status)
                }
                _ => None,
            };
            let code = error
                .decision_failure_code()
                .unwrap_or(DecisionFailureCode::Unknown);
            let label = match status {
                Some(status) => format!("decision_failure:{}:{status}", code.as_code()),
                None => format!("decision_failure:{}", code.as_code()),
            };
            WorkspaceAction::Unsupported { action: label }
        }
    }
}

pub(crate) fn checked_arguments<'a>(
    arguments: &'a Value,
    allowed: &[&str],
    required: &[&str],
) -> Result<&'a Map<String, Value>, ModelError> {
    let object = arguments
        .as_object()
        .ok_or(ModelError::InvalidArguments("arguments must be an object"))?;
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(ModelError::InvalidArguments(
            "contains an unsupported argument",
        ));
    }
    if required.iter().any(|key| !object.contains_key(*key)) {
        return Err(ModelError::InvalidArguments(
            "is missing a required argument",
        ));
    }
    Ok(object)
}

pub(crate) fn string_argument<'a>(
    arguments: &'a Map<String, Value>,
    name: &'static str,
) -> Result<&'a str, ModelError> {
    arguments
        .get(name)
        .and_then(Value::as_str)
        .ok_or(ModelError::InvalidArguments(
            "string arguments must be strings",
        ))
}

pub(crate) fn path_argument(
    arguments: &Map<String, Value>,
    name: &'static str,
) -> Result<PathBuf, ModelError> {
    let path = string_argument(arguments, name)?;
    if path.is_empty() {
        return Err(ModelError::InvalidArguments("paths must not be empty"));
    }
    Ok(PathBuf::from(path))
}

pub(crate) fn positive_integer(
    arguments: &Map<String, Value>,
    name: &'static str,
) -> Result<usize, ModelError> {
    let value = arguments
        .get(name)
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .ok_or(ModelError::InvalidArguments(
            "line numbers and counts must be positive integers",
        ))?;
    usize::try_from(value).map_err(|_| {
        ModelError::InvalidArguments("line number or count is outside the supported range")
    })
}

#[cfg(test)]
mod decision_error_mapping_tests {
    use super::{
        action_from_error, DecisionFailureCode, ModelError, ModelProvider, WorkspaceAction,
    };
    use serde_json::json;

    #[test]
    fn decision_failures_use_stable_machine_readable_codes() {
        let cases = [
            (
                ModelError::DecisionBudgetExhausted,
                "decision_budget_exhausted",
            ),
            (
                ModelError::InvalidModelName("invalid model"),
                "invalid_model_name",
            ),
            (ModelError::RequestEncoding, "request_encoding_failed"),
            (ModelError::RequestTooLarge, "request_too_large"),
            (ModelError::InvalidEndpoint, "invalid_endpoint"),
            (ModelError::ObservationsTooLarge, "context_too_large"),
            (ModelError::RepositoryContextTooLarge, "context_too_large"),
            (ModelError::ServiceUnavailable, "provider_unavailable"),
            (
                ModelError::Transport("connection refused".to_owned()),
                "provider_unavailable",
            ),
            (ModelError::ResponseTooLarge, "response_too_large"),
            (ModelError::HttpStatus(429), "provider_rate_limited"),
            (ModelError::HttpStatus(408), "provider_unavailable"),
            (ModelError::HttpStatus(425), "provider_unavailable"),
            (ModelError::HttpStatus(503), "provider_unavailable"),
            (ModelError::HttpStatus(401), "provider_rejected"),
            (ModelError::InvalidJson, "invalid_provider_response"),
            (
                ModelError::InvalidToolCall("invalid"),
                "invalid_model_output",
            ),
            (
                ModelError::InvalidArguments("invalid"),
                "invalid_action_arguments",
            ),
            (
                ModelError::ProviderTransport(ModelProvider::Anthropic),
                "provider_unavailable",
            ),
            (
                ModelError::ProviderHttpStatus(ModelProvider::Anthropic, 429),
                "provider_rate_limited",
            ),
            (
                ModelError::ProviderHttpStatus(ModelProvider::Anthropic, 408),
                "provider_unavailable",
            ),
            (
                ModelError::ProviderHttpStatus(ModelProvider::Anthropic, 425),
                "provider_unavailable",
            ),
            (
                ModelError::ProviderHttpStatus(ModelProvider::Anthropic, 503),
                "provider_unavailable",
            ),
            (
                ModelError::ProviderHttpStatus(ModelProvider::Anthropic, 401),
                "provider_rejected",
            ),
            (
                ModelError::ProviderResponseTooLarge(ModelProvider::Anthropic),
                "response_too_large",
            ),
            (
                ModelError::ProviderInvalidJson(ModelProvider::Anthropic),
                "invalid_provider_response",
            ),
            (
                ModelError::ProviderInvalidToolCall(ModelProvider::Anthropic, "invalid"),
                "invalid_model_output",
            ),
            (
                ModelError::ProviderInvalidArguments(ModelProvider::Anthropic, "invalid"),
                "invalid_action_arguments",
            ),
        ];

        for (error, code) in cases {
            let expected_code = DecisionFailureCode::from_code(code).expect("known code");
            let status = match &error {
                ModelError::HttpStatus(status) | ModelError::ProviderHttpStatus(_, status) => {
                    Some(*status)
                }
                _ => None,
            };
            let action = match status {
                Some(status) => format!("decision_failure:{code}:{status}"),
                None => format!("decision_failure:{code}"),
            };
            assert_eq!(
                action_from_error(error),
                WorkspaceAction::Unsupported {
                    action: action.clone()
                },
                "decision failure should keep its stable class"
            );
            assert_eq!(expected_code.as_code(), code);
            assert_eq!(
                DecisionFailureCode::from_action_label(&action),
                Some(expected_code)
            );
        }
    }

    #[test]
    fn unknown_tools_preserve_extension_dispatch_arguments() {
        let arguments = json!({"key": "value"});
        let action = action_from_error(ModelError::UnsupportedTool {
            name: "custom_tool".to_owned(),
            arguments: arguments.clone(),
        });
        assert_eq!(
            action,
            WorkspaceAction::Extension {
                name: "custom_tool".to_owned(),
                arguments,
            }
        );

        let provider_arguments = json!({"provider_key": "value"});
        let provider_action = action_from_error(ModelError::ProviderUnsupportedTool {
            provider: ModelProvider::Anthropic,
            name: "custom_provider_tool".to_owned(),
            arguments: provider_arguments.clone(),
        });
        assert_eq!(
            provider_action,
            WorkspaceAction::Extension {
                name: "custom_provider_tool".to_owned(),
                arguments: provider_arguments,
            }
        );
    }

    #[test]
    fn transport_error_details_are_redacted_from_display_and_action() {
        let sentinel = "sk_test_do_not_expose_91f4";
        assert_eq!(
            action_from_error(ModelError::Transport(sentinel.to_owned())),
            WorkspaceAction::Unsupported {
                action: "decision_failure:provider_unavailable".to_owned(),
            }
        );
        let errors = [
            ModelError::DecisionBudgetExhausted,
            ModelError::InvalidModelName("invalid model"),
            ModelError::RequestEncoding,
            ModelError::RequestTooLarge,
            ModelError::InvalidEndpoint,
            ModelError::ObservationsTooLarge,
            ModelError::ServiceUnavailable,
            ModelError::Transport(sentinel.to_owned()),
            ModelError::ResponseTooLarge,
            ModelError::HttpStatus(401),
            ModelError::InvalidJson,
            ModelError::InvalidToolCall("invalid tool call"),
            ModelError::UnsupportedTool {
                name: sentinel.to_owned(),
                arguments: json!({"token": sentinel}),
            },
            ModelError::InvalidArguments("invalid arguments"),
            ModelError::ProviderTransport(ModelProvider::Anthropic),
            ModelError::ProviderHttpStatus(ModelProvider::Anthropic, 401),
            ModelError::ProviderResponseTooLarge(ModelProvider::Anthropic),
            ModelError::ProviderInvalidJson(ModelProvider::Anthropic),
            ModelError::ProviderInvalidToolCall(ModelProvider::Anthropic, "invalid tool call"),
            ModelError::ProviderUnsupportedTool {
                provider: ModelProvider::Anthropic,
                name: sentinel.to_owned(),
                arguments: json!({"token": sentinel}),
            },
            ModelError::ProviderInvalidArguments(ModelProvider::Anthropic, "invalid arguments"),
        ];
        for error in errors {
            assert!(
                !error.to_string().contains(sentinel),
                "{} must not expose the sentinel",
                error
                    .decision_failure_code()
                    .map_or("unsupported tool", |code| code.as_code())
            );
        }
        assert_eq!(
            ModelError::UnsupportedTool {
                name: sentinel.to_owned(),
                arguments: json!({}),
            }
            .decision_failure_code(),
            None
        );
    }
}

#[cfg(test)]
mod offline_read_only_exec_action_tests {
    use super::{action_from_call, ModelError, WorkspaceAction};
    use crate::brain::tool_set::AdvertisedToolNames;
    use serde_json::json;

    fn parse(arguments: serde_json::Value) -> Result<WorkspaceAction, ModelError> {
        action_from_call(
            "offline_read_only_exec",
            &arguments,
            &AdvertisedToolNames::all_builtins(),
        )
    }

    #[test]
    fn model_cannot_select_or_smuggle_a_disposable_workspace_mode() {
        let arguments = json!({
            "executable": "cargo",
            "argv": ["check"],
            "working_directory": ".",
        });
        assert!(matches!(
            action_from_call(
                "offline_bounded_workspace_exec",
                &arguments,
                &AdvertisedToolNames::all_builtins()
            ),
            Err(ModelError::InvalidToolCall("tool was not advertised"))
        ));
        let mut smuggled = arguments;
        smuggled["workspace_mode"] = json!("bounded_copy");
        assert!(parse(smuggled).is_err());
    }

    #[test]
    fn accepts_only_pinned_executable_direct_argv_and_workspace_cwd() {
        let action = parse(json!({
            "executable":"cargo",
            "argv":["metadata", "--format-version=1"],
            "working_directory":"crates/example"
        }))
        .unwrap();

        let WorkspaceAction::OfflineReadOnlyExec { request } = action else {
            panic!("expected a typed direct-argv action");
        };
        assert_eq!(
            request.executable(),
            crate::tools::process::SandboxExecutable::Cargo
        );
        assert_eq!(request.arguments(), &["metadata", "--format-version=1"]);
        assert_eq!(request.working_directory(), "crates/example");
    }

    #[test]
    fn argv_text_is_preserved_as_data_without_shell_parsing() {
        let literal = "--message=$(touch marker); echo still-an-argument";
        let action = parse(json!({
            "executable":"rustc",
            "argv":[literal],
            "working_directory":"."
        }))
        .unwrap();

        let WorkspaceAction::OfflineReadOnlyExec { request } = action else {
            panic!("expected a typed direct-argv action");
        };
        assert_eq!(request.arguments(), &[literal]);
    }

    #[test]
    fn malformed_process_payloads_fail_before_an_action_is_constructed() {
        let invalid = [
            json!({"executable":"/usr/bin/cargo", "argv":["metadata"], "working_directory":"."}),
            json!({"executable":"sh", "argv":["-c", "id"], "working_directory":"."}),
            json!({"executable":"cargo", "argv":[], "working_directory":"."}),
            json!({"executable":"cargo", "argv":[1], "working_directory":"."}),
            json!({"executable":"cargo", "argv":["metadata"], "working_directory":"../outside"}),
            json!({"executable":"cargo", "argv":["metadata"], "working_directory":"." , "env":{"PATH":"/tmp"}}),
            json!({"executable":"cargo", "argv":["metadata"], "working_directory":".", "shell":"sh -c metadata"}),
        ];

        for arguments in invalid {
            assert!(
                matches!(parse(arguments), Err(ModelError::InvalidArguments(_))),
                "malformed payload must be rejected before execution"
            );
        }
    }

    #[test]
    fn argv_bounds_are_checked_before_cloning_into_the_typed_request() {
        let too_many_arguments =
            vec!["x"; rejentt_sandbox::runner_contract::MAX_READ_ONLY_EXEC_ARGUMENTS + 1];
        assert!(matches!(
            parse(
                json!({"executable":"cargo", "argv":too_many_arguments, "working_directory":"."})
            ),
            Err(ModelError::InvalidArguments(_))
        ));

        let too_long =
            "x".repeat(rejentt_sandbox::runner_contract::MAX_READ_ONLY_EXEC_ARGUMENT_BYTES + 1);
        assert!(matches!(
            parse(json!({"executable":"cargo", "argv":[too_long], "working_directory":"."})),
            Err(ModelError::InvalidArguments(_))
        ));

        let over_total = vec!["x".repeat(1_024); 5];
        assert!(matches!(
            parse(json!({"executable":"cargo", "argv":over_total, "working_directory":"."})),
            Err(ModelError::InvalidArguments(_))
        ));
    }
}

#[cfg(test)]
mod full_access_host_process_action_tests {
    use super::{action_from_call, ModelError, WorkspaceAction};
    use crate::brain::tool_set::AdvertisedToolNames;
    use serde_json::json;

    fn parse(arguments: serde_json::Value) -> Result<WorkspaceAction, ModelError> {
        action_from_call(
            "full_access_host_process",
            &arguments,
            &AdvertisedToolNames::all_builtins(),
        )
    }

    #[test]
    fn host_process_preserves_direct_argv_without_shell_interpretation() {
        let literal = "$(touch marker); still-one-argument";
        let action = parse(json!({
            "executable":"/usr/bin/printf",
            "argv":["%s", literal],
            "working_directory":"/tmp"
        }))
        .unwrap();

        let WorkspaceAction::FullAccessHostProcess { request } = action else {
            panic!("expected a typed direct-argv host action");
        };
        assert_eq!(request.executable(), "/usr/bin/printf");
        assert_eq!(request.arguments(), &["%s", literal]);
        assert_eq!(request.working_directory(), std::path::Path::new("/tmp"));
    }

    #[test]
    fn shell_and_environment_fields_are_rejected() {
        for extra in [json!({"shell":"sh -c id"}), json!({"env":{"PATH":"/tmp"}})] {
            let mut arguments = json!({
                "executable":"/usr/bin/true",
                "argv":[],
                "working_directory":"/tmp"
            });
            arguments
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());

            assert!(matches!(
                parse(arguments),
                Err(ModelError::InvalidArguments(_))
            ));
        }
    }
}
