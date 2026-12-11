//! OpenAI Responses provider contract.

use super::super::*;
use crate::agent_loop::{BoundedDecisionSource, WorkspaceAction};
use serde_json::{json, Value};
use std::path::PathBuf;
pub(super) fn openai_function_call(name: &str, arguments: Value) -> Value {
    json!({
        "type": "function_call",
        "name": name,
        "arguments": arguments.to_string()
    })
}

#[test]
fn openai_responses_request_uses_fixed_contract_and_normalizes_one_action() {
    let (address, server) = mock_server(vec![ok(json!({
        "status":"completed",
        "error":null,
        "incomplete_details":null,
        "output":[openai_function_call(
            "create_file",
            json!({"path":"summary.txt", "contents":"from OpenAI"})
        )]
    })
    .to_string())]);
    let api_key = "local-openai-test-key";
    let endpoint = format!("http://{address}/v1/responses");
    let mut source = ResponsesDecisionSource::with_endpoint(
        "test-model:cloud",
        ResponsesProvider::OpenAi,
        api_key,
        3,
        endpoint,
    );
    let action = source.choose_action(
        "Summarize the note",
        &[crate::agent_loop::WorkspaceObservation::FileRead {
            path: PathBuf::from("note.txt"),
            contents: "local-only fixture text".to_owned(),
        }],
    );
    let request = server.join().expect("join OpenAI mock server");
    let raw_request = &request[0];
    let first_line = String::from_utf8_lossy(raw_request)
        .lines()
        .next()
        .expect("request line")
        .to_owned();
    let body = request_body(raw_request);

    assert!(first_line.starts_with("POST /v1/responses "));
    assert_eq!(
        request_header(raw_request, "authorization").as_deref(),
        Some("Bearer local-openai-test-key")
    );
    assert_eq!(body["model"], "test-model:cloud");
    assert_eq!(body["tool_choice"], "required");
    assert_eq!(body["parallel_tool_calls"], false);
    assert_eq!(body["store"], false);
    assert_eq!(body["stream"], false);
    assert!(body["instructions"]
        .as_str()
        .is_some_and(|text| text.contains("exactly one tool call")));
    assert!(body["input"].as_str().is_some_and(|text| {
        text.contains("Summarize the note") && text.contains("local-only fixture text")
    }));
    assert_eq!(body["tools"][0]["type"], "function");
    assert_eq!(body["tools"][0]["name"], "read_file");
    assert_eq!(
        body["tools"][0]["parameters"]["properties"]["path"]["type"],
        "string"
    );
    assert!(!body.to_string().contains(api_key));
    assert_eq!(
        action,
        WorkspaceAction::CreateFile {
            path: PathBuf::from("summary.txt"),
            contents: "from OpenAI".to_owned(),
        }
    );
}

#[test]
fn openai_responses_parser_rejects_malformed_unsupported_and_multiple_calls() {
    let one_call = openai_function_call("complete_task", json!({"result":"done"}));
    let invalid_responses = [
        b"not json".to_vec(),
        json!({"status":"completed", "output":[]})
            .to_string()
            .into_bytes(),
        json!({"status":"incomplete", "output":[one_call.clone()]})
            .to_string()
            .into_bytes(),
        json!({"status":"completed", "output":[one_call.clone(), one_call]})
            .to_string()
            .into_bytes(),
        json!({"status":"completed", "output":[openai_function_call("run_shell", json!({}))]})
            .to_string()
            .into_bytes(),
        json!({"status":"completed", "output":[{
            "type":"function_call", "name":"complete_task", "arguments":"{invalid"
        }]})
        .to_string()
        .into_bytes(),
    ];

    for response in invalid_responses {
        assert!(parse_responses_response(
            &response,
            ModelProvider::OpenAi,
            &all_advertised_tools()
        )
        .is_err());
    }
}

#[test]
fn openai_responses_parser_preserves_optional_validated_call_ids() {
    let response = |call_id: Option<Value>| {
        let mut call = openai_function_call("complete_task", json!({"result":"done"}));
        if let Some(call_id) = call_id {
            call["call_id"] = call_id;
        }
        json!({"status":"completed", "output":[call]}).to_string()
    };

    let selected = crate::brain::parse::parse_responses_response_with_metadata(
        response(Some(json!("call_A-09.:_"))).as_bytes(),
        ModelProvider::OpenAi,
        &all_advertised_tools(),
    )
    .expect("parse valid Responses call ID");
    assert_eq!(
        selected.tool_call_id.as_ref().map(|id| id.as_str()),
        Some("call_A-09.:_")
    );
    assert_eq!(
        selected.action,
        WorkspaceAction::Complete {
            result: "done".to_owned()
        }
    );

    let selected = crate::brain::parse::parse_responses_response_with_metadata(
        response(None).as_bytes(),
        ModelProvider::OpenAi,
        &all_advertised_tools(),
    )
    .expect("missing Responses call ID remains valid");
    assert!(selected.tool_call_id.is_none());

    for invalid_id in [
        json!(""),
        json!("a".repeat(257)),
        json!("call/id"),
        json!("é"),
        Value::Null,
        json!(17),
    ] {
        assert!(
            crate::brain::parse::parse_responses_response_with_metadata(
                response(Some(invalid_id.clone())).as_bytes(),
                ModelProvider::OpenAi,
                &all_advertised_tools(),
            )
            .is_err(),
            "accepted invalid Responses call ID {invalid_id:?}"
        );
    }
}

#[test]
fn openai_responses_usage_is_optional_exact_and_requires_an_accepted_decision() {
    use crate::brain::parse::parse_responses_decision;
    let verbs = crate::brain::AdvertisedToolNames::all_builtins();
    let mut response = json!({
        "status": "completed",
        "output": [openai_function_call("complete_task", json!({"result":"done"}))]
    });
    let parse = |response: &Value| {
        parse_responses_decision(
            response.to_string().as_bytes(),
            ModelProvider::OpenAi,
            &verbs,
        )
    };
    assert_eq!(parse(&response).unwrap().1, None);
    response["usage"] = json!({
        "input_tokens": 12,
        "output_tokens": 0,
        "input_tokens_details": {"cached_tokens": 2},
        "output_tokens_details": {"reasoning_tokens": null},
    });
    let usage = parse(&response).unwrap().1.unwrap();
    assert_eq!(usage.prompt_tokens, Some(12));
    assert_eq!(usage.completion_tokens, Some(0));
    assert_eq!(usage.total_tokens, None);
    assert_eq!(usage.cached_prompt_tokens, Some(2));
    assert_eq!(usage.reasoning_completion_tokens, None);
    response["usage"]["total_tokens"] = json!(13);
    assert_eq!(parse(&response).unwrap().1, None);
    response["usage"]["total_tokens"] = json!(12);
    response["usage"]["input_tokens_details"]["cached_tokens"] = json!(13);
    assert_eq!(parse(&response).unwrap().1, None);
    response["usage"]["input_tokens_details"]["cached_tokens"] = json!(2);
    response["status"] = json!("incomplete");
    assert!(parse(&response).is_err());
    response["status"] = json!("completed");
    response["output"][0]["name"] = json!("unknown_tool");
    assert!(parse(&response).is_err());
}

#[test]
fn openai_responses_rejects_contradictory_partial_totals_without_rejecting_action() {
    use crate::brain::parse::parse_responses_decision;
    let verbs = crate::brain::AdvertisedToolNames::all_builtins();
    for (field, is_input) in [("input_tokens", true), ("output_tokens", false)] {
        let mut response = json!({
            "status": "completed",
            "output": [openai_function_call("complete_task", json!({"result":"done"}))],
            "usage": {"total_tokens":3}
        });
        let parse = |response: &Value| {
            parse_responses_decision(
                response.to_string().as_bytes(),
                ModelProvider::OpenAi,
                &verbs,
            )
            .expect("usage is advisory and does not reject a valid decision")
        };
        response["usage"][field] = json!(12);
        assert_eq!(parse(&response).1, None, "known {field} exceeds total");
        response["usage"][field] = json!(3);
        let usage = parse(&response).1.expect("consistent partial report");
        assert_eq!(usage.prompt_tokens, is_input.then_some(3));
        assert_eq!(usage.completion_tokens, (!is_input).then_some(3));
        assert_eq!(usage.total_tokens, Some(3));
    }
}

#[test]
fn openai_responses_usage_subsets_must_fit_reported_total_without_parents() {
    use crate::brain::parse::parse_responses_decision;
    let verbs = all_advertised_tools();
    for invalid_usage in [
        json!({"total_tokens":3, "input_tokens_details":{"cached_tokens":4}}),
        json!({"total_tokens":3, "output_tokens_details":{"reasoning_tokens":4}}),
        json!({"total_tokens":3, "input_tokens_details":{"cached_tokens":2},
            "output_tokens_details":{"reasoning_tokens":2}}),
        json!({"total_tokens":3, "input_tokens":2,
            "output_tokens_details":{"reasoning_tokens":2}}),
        json!({"total_tokens":u64::MAX, "input_tokens_details":{"cached_tokens":u64::MAX},
            "output_tokens_details":{"reasoning_tokens":1}}),
    ] {
        let response = json!({
            "status":"completed",
            "output":[openai_function_call("complete_task", json!({"result":"done"}))],
            "usage":invalid_usage,
        });
        let (_, usage) = parse_responses_decision(
            response.to_string().as_bytes(),
            ModelProvider::OpenAi,
            &verbs,
        )
        .expect("completed decision must not be rejected");
        assert_eq!(
            usage, None,
            "subset lower bound exceeds total: {invalid_usage}"
        );
    }

    let response = json!({
        "status":"completed",
        "output":[openai_function_call("complete_task", json!({"result":"done"}))],
        "usage":{"total_tokens":3, "input_tokens_details":{"cached_tokens":2},
            "output_tokens_details":{"reasoning_tokens":1}},
    });
    let usage = parse_responses_decision(
        response.to_string().as_bytes(),
        ModelProvider::OpenAi,
        &verbs,
    )
    .unwrap()
    .1
    .unwrap();
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (None, None));
    assert_eq!(
        (
            usage.cached_prompt_tokens,
            usage.reasoning_completion_tokens,
            usage.total_tokens
        ),
        (Some(2), Some(1), Some(3))
    );
}
