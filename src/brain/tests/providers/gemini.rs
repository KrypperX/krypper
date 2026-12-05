//! Gemini generateContent provider contract.

use super::super::*;
use crate::agent_loop::{
    run_goal_turn_with_budget, BoundedDecisionSource, GoalTurnStopReason, WorkspaceAction,
    WorkspaceObservation,
};
use serde_json::{json, Value};
use std::path::PathBuf;
pub(super) fn gemini_function_call(name: &str, arguments: Value) -> Value {
    json!({"functionCall":{"name":name,"args":arguments}})
}

pub(super) fn gemini_response(parts: Vec<Value>) -> String {
    gemini_response_with_finish_reason(parts, "STOP")
}

fn gemini_response_with_finish_reason(parts: Vec<Value>, finish_reason: &str) -> String {
    json!({
        "candidates":[{
            "finishReason":finish_reason,
            "content":{"role":"model","parts":parts}
        }]
    })
    .to_string()
}

#[test]
fn gemini_model_name_builds_only_a_safe_fixed_generate_content_path() {
    assert_eq!(
        gemini_generate_content_endpoint("gemini-2.5-flash").expect("valid model endpoint"),
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent"
    );
    for invalid in [
        "",
        ".",
        "..",
        "gemini/other",
        "gemini\\other",
        "gemini?query",
        "gemini#fragment",
        "gemini%2fother",
        "https://example.test/model",
    ] {
        assert!(
            validate_model_name_for_provider(invalid, ModelProvider::Gemini).is_err(),
            "accepted unsafe Gemini model name {invalid:?}"
        );
        assert!(gemini_generate_content_endpoint(invalid).is_err());
    }
}

#[test]
fn gemini_generate_content_uses_native_schema_api_key_and_one_bounded_action() {
    let key = "local-gemini-test-key";
    let response = gemini_response(vec![gemini_function_call(
        "read_file",
        json!({"path":"plan.md"}),
    )]);
    let (address, server) = mock_server(vec![ok(response)]);
    let endpoint = format!("http://{address}/v1beta/models/test-model:generateContent");
    let mut source = GeminiDecisionSource::with_endpoint("test-model", key, 3, endpoint);
    let action = source.choose_action(
        "Inspect the plan and create a result",
        &[crate::agent_loop::WorkspaceObservation::FileRead {
            path: PathBuf::from("brief.txt"),
            contents: "local-only fixture contents".to_owned(),
        }],
    );
    let requests = server.join().expect("join Gemini mock server");
    let request = requests.first().expect("one Gemini request");
    let request_line = String::from_utf8_lossy(request)
        .lines()
        .next()
        .expect("request line")
        .to_owned();

    assert!(request_line.starts_with("POST /v1beta/models/test-model:generateContent "));
    assert_eq!(
        request_header(request, "x-goog-api-key").as_deref(),
        Some(key)
    );
    assert_eq!(request_header(request, "authorization"), None);
    let body = request_body(request);
    assert!(body["systemInstruction"]["parts"][0]["text"]
        .as_str()
        .is_some_and(|text| text.contains("Select exactly one tool call")));
    assert_eq!(body["contents"][0]["role"], "user");
    let prompt = body["contents"][0]["parts"][0]["text"]
        .as_str()
        .expect("Gemini user prompt");
    assert!(prompt.contains("Inspect the plan and create a result"));
    assert!(prompt.contains("local-only fixture contents"));
    assert!(prompt.contains("including this decision: 3"));
    assert_eq!(body["generationConfig"]["candidateCount"], 1);
    assert_eq!(body["toolConfig"]["functionCallingConfig"]["mode"], "ANY");
    let declarations = body["tools"][0]["functionDeclarations"]
        .as_array()
        .expect("Gemini function declarations");
    let names = declarations
        .iter()
        .filter_map(|declaration| declaration["name"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "read_file",
            "read_range",
            "list_directory",
            "create_directory",
            "search_text",
            "search_tree_text",
            "create_file",
            "replace_text",
            "apply_patch",
            "offline_cargo_test",
            "offline_read_only_exec",
            "isolated_loopback_read_only_exec",
            "managed_connect_read_only_exec",
            "full_access_host_process",
            "complete_task"
        ]
    );
    let allowed = body["toolConfig"]["functionCallingConfig"]["allowedFunctionNames"]
        .as_array()
        .expect("allowed Gemini function names")
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    assert_eq!(allowed, names);
    let read_range = declarations
        .iter()
        .find(|declaration| declaration["name"] == "read_range")
        .expect("read_range declaration");
    assert_eq!(read_range["parameters"]["type"], "OBJECT");
    assert_eq!(
        read_range["parameters"]["properties"]["path"]["type"],
        "STRING"
    );
    assert_eq!(
        read_range["parameters"]["properties"]["max_lines"]["type"],
        "INTEGER"
    );
    assert!(read_range["parameters"]
        .get("additionalProperties")
        .is_none());
    assert!(read_range["parameters"]["properties"]["max_lines"]
        .get("maximum")
        .is_none());
    assert!(read_range["parameters"]["properties"]["max_lines"]
        .get("minimum")
        .is_none());
    assert!(!body.to_string().contains(key));
    assert_eq!(
        action,
        WorkspaceAction::ReadFile {
            path: PathBuf::from("plan.md")
        }
    );
}

#[test]
fn gemini_response_parser_preserves_optional_validated_function_call_ids() {
    let response = |id: Option<Value>| {
        let mut call = gemini_function_call("complete_task", json!({"result":"done"}));
        if let Some(id) = id {
            call["functionCall"]["id"] = id;
        } else {
            call["functionCall"].as_object_mut().unwrap().remove("id");
        }
        gemini_response(vec![call])
    };

    let selected = crate::brain::parse_gemini::parse_gemini_response_with_metadata(
        response(Some(json!("gemini_A-09.:_"))).as_bytes(),
        &all_advertised_tools(),
    )
    .expect("parse valid Gemini function-call ID");
    assert_eq!(
        selected.tool_call_id.as_ref().map(|id| id.as_str()),
        Some("gemini_A-09.:_")
    );
    assert_eq!(
        selected.action,
        WorkspaceAction::Complete {
            result: "done".to_owned()
        }
    );

    let selected = crate::brain::parse_gemini::parse_gemini_response_with_metadata(
        response(None).as_bytes(),
        &all_advertised_tools(),
    )
    .expect("missing Gemini ID remains valid");
    assert!(selected.tool_call_id.is_none());

    for invalid_id in [
        json!(""),
        json!("a".repeat(257)),
        json!("gemini/id"),
        json!("é"),
        Value::Null,
        json!(17),
    ] {
        assert!(
            crate::brain::parse_gemini::parse_gemini_response_with_metadata(
                response(Some(invalid_id.clone())).as_bytes(),
                &all_advertised_tools(),
            )
            .is_err(),
            "accepted invalid Gemini function-call ID {invalid_id:?}"
        );
    }
}

#[test]
fn gemini_response_parser_requires_exactly_one_well_formed_supported_call() {
    let one_call = gemini_function_call("complete_task", json!({"result":"done"}));
    let invalid_responses = [
        b"not json".to_vec(),
        json!({"candidates":[]}).to_string().into_bytes(),
        gemini_response(vec![json!({"text":"no function call"})]).into_bytes(),
        gemini_response(vec![one_call.clone(), one_call.clone()]).into_bytes(),
        json!({"candidates":[
            {"content":{"parts":[one_call.clone()]}},
            {"content":{"parts":[one_call.clone()]}}
        ]})
        .to_string()
        .into_bytes(),
        json!({"candidates":[{
            "finishReason":"MALFORMED_FUNCTION_CALL",
            "content":{"parts":[one_call.clone()]}
        }]})
        .to_string()
        .into_bytes(),
        json!({"candidates":[{
            "finishReason":"SAFETY",
            "content":{"role":"model","parts":[one_call.clone()]}
        }]})
        .to_string()
        .into_bytes(),
        json!({"candidates":[{
            "finishReason":"MAX_TOKENS",
            "content":{"role":"model","parts":[one_call.clone()]}
        }]})
        .to_string()
        .into_bytes(),
        json!({"candidates":[{
            "content":{"role":"user","parts":[one_call.clone()]}
        }]})
        .to_string()
        .into_bytes(),
        json!({"candidates":[
            {"content":{"role":"model","parts":[one_call.clone()]}},
            {"content":{"role":"model"}}
        ]})
        .to_string()
        .into_bytes(),
        gemini_response(vec![json!({"functionCall":{"args":{"result":"done"}}})]).into_bytes(),
        gemini_response(vec![
            json!({"functionCall":{"name":"complete_task","args":"not an object"}}),
        ])
        .into_bytes(),
        gemini_response(vec![gemini_function_call(
            "run_shell",
            json!({"command":"unsafe"}),
        )])
        .into_bytes(),
    ];

    for response in invalid_responses {
        assert!(parse_gemini_response(&response, &all_advertised_tools()).is_err());
    }
}

#[test]
fn gemini_parser_keeps_local_argument_bounds_authoritative() {
    for (name, args) in [
        (
            "read_range",
            json!({"path":"plan.md","start_line":1,"max_lines":201}),
        ),
        (
            "search_text",
            json!({"directory":".","query":"x".repeat(4097)}),
        ),
    ] {
        assert!(parse_gemini_response(
            gemini_response(vec![gemini_function_call(name, args)]).as_bytes(),
            &all_advertised_tools()
        )
        .is_err());
    }
}

#[test]
fn gemini_invalid_call_responses_fail_without_executing_workspace_actions() {
    let invalid_responses = [
        gemini_response(vec![json!({"text":"no function call"})]),
        gemini_response(vec![
            gemini_function_call(
                "create_file",
                json!({"path":"must-not-exist.txt","contents":"blocked"}),
            ),
            gemini_function_call("complete_task", json!({"result":"done"})),
        ]),
        gemini_response(vec![gemini_function_call(
            "create_file",
            json!({"path":"must-not-exist.txt"}),
        )]),
        gemini_response(vec![gemini_function_call(
            "run_shell",
            json!({"command":"touch must-not-exist.txt"}),
        )]),
    ];

    // A complete-looking function call in a non-successful response must not
    // reach dispatch. Exercise the Gemini adapter and Harness, not just parsing.
    let stopped_before_completion = ["MAX_TOKENS", "SAFETY"].map(|finish_reason| {
        gemini_response_with_finish_reason(
            vec![gemini_function_call(
                "create_file",
                json!({"path":"must-not-exist.txt","contents":"not a complete decision"}),
            )],
            finish_reason,
        )
    });

    // A top-level provider failure cannot be overridden by a normal-looking
    // STOP candidate in the same ordinary response.
    let rejected_by_provider = [
        ("promptFeedback", json!({"blockReason":"SAFETY"})),
        ("error", json!({"message":"private-provider-diagnostic"})),
    ]
    .map(|(key, value)| {
        let response = gemini_response_with_finish_reason(
            vec![gemini_function_call(
                "create_file",
                json!({"path":"must-not-exist.txt","contents":"provider rejected this decision"}),
            )],
            "STOP",
        );
        let mut body: Value = serde_json::from_str(&response).unwrap();
        body[key] = value;
        body.to_string()
    });
    let unsupported_continuations = [
        (
            "partialArgs",
            json!([{"jsonPath":"$.contents","stringValue":"partial"}]),
        ),
        ("willContinue", json!(true)),
    ]
    .map(|(key, value)| {
        let mut part = gemini_function_call(
            "create_file",
            json!({"path":"must-not-exist.txt","contents":"unfinished decision"}),
        );
        part["functionCall"][key] = value;
        gemini_response_with_finish_reason(vec![part], "STOP")
    });
    for response in invalid_responses
        .into_iter()
        .chain(stopped_before_completion)
        .chain(rejected_by_provider)
        .chain(unsupported_continuations)
    {
        let (address, stop_server, server) = mock_server_recording_until_stopped(ok(response));
        let workspace = TempDir::new();
        let (result, session, task_id, turn_id) = in_workspace(workspace.path(), || {
            let (mut session, task_id, turn_id) = running_turn();
            let mut source = GeminiDecisionSource::with_endpoint(
                "test-model",
                "local-gemini-key",
                2,
                format!("http://{address}/v1beta/models/test-model:generateContent"),
            );
            let result = run_goal_turn_with_budget(
                &mut session,
                task_id,
                turn_id,
                "Reject an invalid function call response",
                2,
                &mut source,
            );
            (result, session, task_id, turn_id)
        });
        stop_server
            .send(())
            .expect("stop Gemini request recording server");
        let requests = server.join().expect("join Gemini mock server");
        let result = result.expect("invalid call failure is recorded in the turn");

        assert_eq!(result.stop_reason(), GoalTurnStopReason::ActionFailed);
        assert_failed_turn(&result, &session, task_id, turn_id);
        assert!(!workspace.path().join("must-not-exist.txt").exists());
        assert_eq!(requests.len(), 1, "unexpected repeated Gemini request");
    }
}

struct StreamingGeminiTestSource(GeminiDecisionSource);

impl BoundedDecisionSource for StreamingGeminiTestSource {
    fn choose_action(
        &mut self,
        goal: &str,
        observations: &[WorkspaceObservation],
    ) -> WorkspaceAction {
        self.choose_action_with_root_project_guidance(goal, observations, None)
    }

    fn needs_root_project_guidance(&self) -> bool {
        true
    }

    fn choose_action_with_root_project_guidance(
        &mut self,
        goal: &str,
        observations: &[WorkspaceObservation],
        guidance: Option<&str>,
    ) -> WorkspaceAction {
        self.0
            .choose_action_streaming_for_test(goal, observations, guidance, None)
    }
}

#[test]
fn gemini_stream_does_not_execute_a_call_before_terminal_validation() {
    let call = format!(
        "data: {}\n\n",
        json!({"candidates":[{"index":0,"content":{"role":"model","parts":[{
            "functionCall":{"name":"create_file","args":{
                "path":"must-not-exist.txt","contents":"blocked"
            }}
        }]}}]})
    );
    let terminal = format!(
        "data: {}\n\n",
        json!({"candidates":[{"index":0,"finishReason":"STOP"}]})
    );
    let provider_error = format!(
        "data: {}\n\n",
        json!({"error":{"code":503,"status":"UNAVAILABLE"}})
    );

    for (scenario, response) in [
        ("missing terminal", call.clone()),
        (
            "error after STOP",
            format!("{call}{terminal}{provider_error}"),
        ),
    ] {
        let (address, stop_server, server) = mock_server_recording_until_stopped(ok(response));
        let workspace = TempDir::new();
        let (result, session, task_id, turn_id) = in_workspace(workspace.path(), || {
            let (mut session, task_id, turn_id) = running_turn();
            let source = GeminiDecisionSource::with_stream_endpoint_for_test(
                format!("http://{address}/v1beta/models/test-model:generateContent"),
                format!("http://{address}/v1beta/models/test-model:streamGenerateContent?alt=sse"),
            );
            let mut source = StreamingGeminiTestSource(source);
            let result = run_goal_turn_with_budget(
                &mut session,
                task_id,
                turn_id,
                "Do not execute a streamed action before terminal validation",
                2,
                &mut source,
            );
            (result, session, task_id, turn_id)
        });
        stop_server
            .send(())
            .expect("stop Gemini request recording server");
        let requests = server.join().expect("join Gemini stream server");
        let result = result.expect("incomplete stream failure is recorded in the turn");

        assert_eq!(
            result.stop_reason(),
            GoalTurnStopReason::ActionFailed,
            "{scenario}"
        );
        assert_failed_turn(&result, &session, task_id, turn_id);
        assert!(!workspace.path().join("must-not-exist.txt").exists());
        assert_eq!(
            requests.len(),
            1,
            "unexpected repeated Gemini request after {scenario}"
        );
    }
}

#[test]
fn gemini_provider_errors_never_echo_api_keys_or_response_bodies() {
    let key = "local-gemini-error-key";
    let (address, server) = mock_server(vec![MockResponse {
        status: 401,
        body: json!({"error":{"message":key}}).to_string(),
    }]);
    let mut source = GeminiDecisionSource::with_endpoint(
        "test-model",
        key,
        1,
        format!("http://{address}/v1beta/models/test-model:generateContent"),
    );
    let action = source.choose_action("Test a failed Gemini request", &[]);
    let requests = server.join().expect("join Gemini error mock server");
    let request = requests.first().expect("one failed Gemini request");
    assert_eq!(
        request_header(request, "x-goog-api-key").as_deref(),
        Some(key)
    );
    assert!(!request_body(request).to_string().contains(key));

    let WorkspaceAction::Unsupported { action } = action else {
        panic!("provider error should fail as an unsupported bounded action");
    };
    assert!(action.contains("401"));
    assert!(!action.contains(key));
    assert!(!action.contains("error\":{\"message"));
}
