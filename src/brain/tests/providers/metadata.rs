use super::super::*;
use crate::agent_loop::{BoundedDecisionSource, WorkspaceAction};
use crate::contracts::tool_call_id::ToolCallId;
use std::sync::atomic::AtomicBool;

const CALL_ID: &str = "provider-call-17";

fn assert_selection_id(
    selection: crate::contracts::goal_turn::DecisionSelection,
    expected: Option<&str>,
) {
    assert_eq!(
        selection.tool_call_id.as_ref().map(ToolCallId::as_str),
        expected
    );
    assert_eq!(
        selection.action,
        WorkspaceAction::Complete {
            result: "done".to_owned()
        }
    );
}

fn ollama_response(id: Option<&str>) -> String {
    let mut call = json!({
        "function": { "name": "complete_task", "arguments": {"result":"done"} }
    });
    if let Some(id) = id {
        call["id"] = json!(id);
    }
    json!({"message":{"role":"assistant","tool_calls":[call]}}).to_string()
}

fn hosted_responses() -> [String; 5] {
    [
        json!({"candidates":[{"finishReason":"STOP","content":{"role":"model","parts":[{"functionCall":{"id":CALL_ID,"name":"complete_task","args":{"result":"done"}}}]}}]}).to_string(),
        json!({"status":"completed","output":[{"type":"function_call","call_id":CALL_ID,"name":"complete_task","arguments":"{\"result\":\"done\"}"}]}).to_string(),
        json!({"stop_reason":"tool_use","content":[{"type":"tool_use","id":CALL_ID,"name":"complete_task","input":{"result":"done"}}]}).to_string(),
        json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","tool_calls":[{"id":CALL_ID,"type":"function","function":{"name":"complete_task","arguments":"{\"result\":\"done\"}"}}]}}]}).to_string(),
        json!({"candidates":[{"finishReason":"STOP","content":{"role":"model","parts":[{"functionCall":{"name":"complete_task","args":{"result":"done"}}}]}}]}).to_string(),
    ]
}

#[test]
fn ollama_decision_selection_carries_only_the_current_call_id() {
    let (address, server) = mock_server(vec![
        ok(ollama_response(Some(CALL_ID))),
        ok(ollama_response(None)),
    ]);
    let mut source = OllamaDecisionSource::with_endpoint("test-model", 2, address);

    assert_selection_id(
        source.choose_action_with_metadata("goal", &[], None, None),
        Some(CALL_ID),
    );
    assert_selection_id(
        source.choose_action_with_metadata("goal", &[], None, None),
        None,
    );
    assert_eq!(server.join().expect("join Ollama mock").len(), 2);
}

#[test]
fn ollama_streaming_decision_selection_carries_the_call_id_from_the_same_request() {
    let body = format!(
        "{}\n{}\n",
        json!({
            "message": {
                "role": "assistant",
                "tool_calls": [{
                    "id": CALL_ID,
                    "function": {
                        "name": "complete_task",
                        "arguments": {"result":"done"}
                    }
                }]
            },
            "done": false
        }),
        json!({
            "message": {"role":"assistant","content":""},
            "done_reason":"stop",
            "done": true
        })
    );
    let (address, server) = mock_server(vec![ok(body)]);
    let mut source = OllamaDecisionSource::with_streaming_endpoint("test-model", 1, address);

    assert_selection_id(
        source.choose_action_with_metadata("goal", &[], None, None),
        Some(CALL_ID),
    );
    assert_eq!(server.join().expect("join Ollama streaming mock").len(), 1);
}

#[test]
fn cancelled_metadata_decision_has_no_stale_id_and_sends_no_second_request() {
    let (address, server) = mock_server(vec![ok(ollama_response(Some(CALL_ID)))]);
    let mut source = OllamaDecisionSource::with_endpoint("test-model", 2, address);
    assert_selection_id(
        source.choose_action_with_metadata("goal", &[], None, None),
        Some(CALL_ID),
    );

    let cancellation = AtomicBool::new(true);
    let selection = source.choose_action_with_metadata("goal", &[], None, Some(&cancellation));
    assert_eq!(selection.action, WorkspaceAction::Cancel);
    assert_eq!(selection.tool_call_id, None);
    assert_eq!(server.join().expect("join Ollama mock").len(), 1);
}

#[test]
fn hosted_decision_sources_return_call_ids_from_their_single_request() {
    let responses = hosted_responses();
    let constructors: [fn(String) -> Box<dyn BoundedDecisionSource>; 4] = [
        |endpoint| {
            Box::new(GeminiDecisionSource::with_endpoint(
                "test-model",
                "key",
                1,
                endpoint,
            ))
        },
        |endpoint| {
            Box::new(ResponsesDecisionSource::with_endpoint(
                "test-model",
                ResponsesProvider::OpenAi,
                "key",
                1,
                endpoint,
            ))
        },
        |endpoint| {
            Box::new(AnthropicDecisionSource::with_endpoint(
                "test-model",
                "key",
                1,
                endpoint,
            ))
        },
        |endpoint| {
            Box::new(OpenAiCompatibleDecisionSource::with_endpoint(
                "test-model",
                OpenAiCompatibleProvider::Groq,
                "key",
                1,
                endpoint,
            ))
        },
    ];
    let endpoint_paths = [
        "/v1beta/models/test-model:generateContent?key=key",
        "/v1/responses",
        "/v1/messages",
        "/v1/chat/completions",
    ];

    for (response, (construct, path)) in responses[..4]
        .iter()
        .zip(constructors.into_iter().zip(endpoint_paths))
    {
        let (address, server) = mock_server(vec![ok(response.clone())]);
        let mut source = construct(format!("http://{address}{path}"));
        assert_selection_id(
            source.choose_action_with_metadata("goal", &[], None, None),
            Some(CALL_ID),
        );
        assert_eq!(server.join().expect("join hosted mock").len(), 1);
    }
}

#[test]
fn compatible_profile_decision_source_preserves_the_provider_call_id() {
    let response = json!({
        "choices": [{
            "finish_reason": "tool_calls",
            "message": {
                "role": "assistant",
                "tool_calls": [{
                    "id": CALL_ID,
                    "type": "function",
                    "function": {
                        "name": "complete_task",
                        "arguments": "{\"result\":\"done\"}"
                    }
                }]
            }
        }]
    })
    .to_string();
    let (address, server) = mock_server(vec![ok(response)]);
    let endpoint = format!("http://{address}/v1/chat/completions");
    let mut source = OpenAiCompatibleDecisionSource::with_profile_endpoint(
        "test-model",
        "key".to_owned(),
        1,
        endpoint,
    );

    assert_selection_id(
        source.choose_action_with_metadata("goal", &[], None, None),
        Some(CALL_ID),
    );
    assert_eq!(
        server.join().expect("join compatible profile mock").len(),
        1
    );
}

#[test]
fn gemini_response_without_id_does_not_inherit_a_previous_providers_id() {
    let responses = hosted_responses();
    let (address, server) = mock_server(vec![ok(responses[0].clone()), ok(responses[4].clone())]);
    let endpoint = format!("http://{address}/v1beta/models/test-model:generateContent?key=key");
    let mut source = GeminiDecisionSource::with_endpoint("test-model", "key", 2, endpoint);

    assert_selection_id(
        source.choose_action_with_metadata("goal", &[], None, None),
        Some(CALL_ID),
    );
    assert_selection_id(
        source.choose_action_with_metadata("goal", &[], None, None),
        None,
    );
    assert_eq!(server.join().expect("join Gemini mock").len(), 2);
}

#[test]
fn cancelled_ollama_decision_discards_unread_final_usage() {
    let mut response: serde_json::Value = serde_json::from_str(&ollama_response(None)).unwrap();
    response["done"] = json!(true);
    response["prompt_eval_count"] = json!(7);
    let (address, server) = mock_server(vec![ok(response.to_string()), ok(response.to_string())]);
    let mut source = OllamaDecisionSource::with_endpoint("test-model", 3, address);

    assert_selection_id(
        source.choose_action_with_metadata("goal", &[], None, None),
        None,
    );
    let usage = source
        .take_token_usage()
        .expect("one-sided input was reported");
    assert_eq!(
        (usage.prompt_tokens, usage.completion_tokens),
        (Some(7), None)
    );
    assert_selection_id(
        source.choose_action_with_metadata("goal", &[], None, None),
        None,
    );

    let cancelled = AtomicBool::new(true);
    let cancelled_selection =
        source.choose_action_with_metadata("goal", &[], None, Some(&cancelled));
    assert_eq!(cancelled_selection.action, WorkspaceAction::Cancel);
    assert!(source.take_token_usage().is_none());
    assert_eq!(server.join().expect("join Ollama mock").len(), 2);
}
