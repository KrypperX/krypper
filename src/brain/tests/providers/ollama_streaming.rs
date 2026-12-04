//! Ollama's native NDJSON decision stream.

use super::super::*;
use crate::agent_loop::{
    run_goal_turn_with_budget, BoundedDecisionSource, GoalTurnStopReason, WorkspaceAction,
};
use serde_json::{json, Value};

fn ndjson(records: &[Value]) -> String {
    let mut body = records
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    body.push('\n');
    body
}

fn complete_task_response(result: &str) -> String {
    json!({
        "message": {
            "role": "assistant",
            "tool_calls": [{
                "function": {
                    "name": "complete_task",
                    "arguments": {"result": result}
                }
            }]
        }
    })
    .to_string()
}

fn streamed_tool_response(call_id: Option<Value>) -> String {
    let mut call = json!({
        "function": {
            "name": "complete_task",
            "arguments": {"result": "done"}
        }
    });
    if let Some(call_id) = call_id {
        call["id"] = call_id;
    }
    ndjson(&[
        json!({
            "message": {"role":"assistant","tool_calls":[call]},
            "done": false
        }),
        json!({
            "message": {"role":"assistant","content":""},
            "done_reason":"stop",
            "done": true
        }),
    ])
}

fn assert_stream_fails_closed(body: String) {
    let (address, server) = mock_server(vec![ok(body)]);
    let mut source = OllamaDecisionSource::with_streaming_endpoint("test-model", 1, address);

    let action = source.choose_action("Finish the requested task", &[]);
    assert!(matches!(action, WorkspaceAction::Unsupported { .. }));

    let requests = server.join().expect("join Ollama mock server");
    assert_eq!(requests.len(), 1, "a failed stream is never replayed");
    assert_eq!(request_json(&requests[0])["stream"], true);
}

#[test]
fn ollama_streaming_is_opt_in_and_validates_action_after_terminal_record() {
    let body = ndjson(&[
        json!({
            "message": {
                "role": "assistant",
                "thinking": "private model reasoning",
                "tool_calls": [{
                    "function": {
                        "name": "complete_task",
                        "arguments": {"result": "done"}
                    }
                }]
            },
            "done": false
        }),
        json!({
            "message": {"role": "assistant", "content": ""},
            "done_reason": "stop",
            "done": true
        }),
    ]);
    let (address, server) = mock_server(vec![ok(body)]);
    let mut source = OllamaDecisionSource::with_streaming_endpoint("test-model", 1, address);

    let action = source.choose_action("Finish the requested task", &[]);
    assert_eq!(
        action,
        WorkspaceAction::Complete {
            result: "done".to_owned()
        }
    );

    let requests = server.join().expect("join Ollama mock server");
    assert_eq!(requests.len(), 1);
    assert_eq!(request_json(&requests[0])["stream"], true);
    assert_eq!(
        request_header(&requests[0], "accept").as_deref(),
        Some("application/x-ndjson")
    );

    let (address, server) = mock_server(vec![ok(complete_task_response("done"))]);
    let mut source = OllamaDecisionSource::with_endpoint("test-model", 1, address);
    let non_stream_action = source.choose_action("Finish the requested task", &[]);
    let requests = server.join().expect("join Ollama mock server");

    assert_eq!(non_stream_action, action);
    assert_eq!(request_json(&requests[0])["stream"], false);
}

#[test]
fn ollama_streaming_accepts_optional_call_ids_and_rejects_malformed_ids() {
    for call_id in [Some(json!("ollama_A-09.:_")), None] {
        let (address, server) = mock_server(vec![ok(streamed_tool_response(call_id))]);
        let mut source = OllamaDecisionSource::with_streaming_endpoint("test-model", 1, address);
        assert_eq!(
            source.choose_action("Finish the requested task", &[]),
            WorkspaceAction::Complete {
                result: "done".to_owned()
            }
        );
        assert_eq!(server.join().expect("join Ollama mock server").len(), 1);
    }

    for invalid_id in [
        json!(""),
        json!("a".repeat(257)),
        json!("ollama/id"),
        json!("é"),
        Value::Null,
        json!(17),
    ] {
        let (address, server) =
            mock_server(vec![ok(streamed_tool_response(Some(invalid_id.clone())))]);
        let mut source = OllamaDecisionSource::with_streaming_endpoint("test-model", 1, address);
        assert!(
            matches!(
                source.choose_action("Finish the requested task", &[]),
                WorkspaceAction::Unsupported { .. }
            ),
            "accepted malformed streamed call ID {invalid_id:?}"
        );
        assert_eq!(server.join().expect("join Ollama mock server").len(), 1);
    }
}

#[test]
fn ollama_streaming_rejects_a_tool_call_without_a_terminal_record() {
    let body = ndjson(&[json!({
        "message": {
            "role": "assistant",
            "tool_calls": [{
                "function": {
                    "name": "complete_task",
                    "arguments": {"result": "must not dispatch"}
                }
            }]
        },
        "done": false
    })]);
    let (address, server) = mock_server(vec![ok(body)]);
    let mut source = OllamaDecisionSource::with_streaming_endpoint("test-model", 1, address);

    let action = source.choose_action("Finish the requested task", &[]);
    assert!(matches!(action, WorkspaceAction::Unsupported { .. }));

    let requests = server.join().expect("join Ollama mock server");
    assert_eq!(requests.len(), 1, "a failed stream is never replayed");
    assert_eq!(request_json(&requests[0])["stream"], true);
}

#[test]
fn ollama_stream_cancelled_after_one_effect_discards_the_in_flight_decision() {
    use crate::task_lifecycle::TaskActivityKind;
    use crate::tools::permission_policy::PermissionMode;
    use std::sync::atomic::Ordering;

    fn create_record(path: &str, call_id: &str) -> MockResponse {
        ok(ndjson(&[json!({
            "done": true,
            "done_reason": "stop",
            "message": {"role": "assistant", "tool_calls": [{
                "id": call_id,
                "function": {
                    "name": "create_file",
                    "arguments": {"path": path, "contents": "synthetic report"}
                }
            }]}
        })]))
    }

    let workspace = TempDir::new();
    let goal = "Write a local report";
    let (mut session, task_id, turn_id) = running_turn_in_workspace(workspace.path(), goal);
    session
        .set_task_permission_mode(task_id, PermissionMode::Ask, false)
        .expect("install the existing task cancellation flag");
    let cancellation = session.task_cancellation_flag(task_id).unwrap();
    let (address, stop, server) = mock_server_recording_script(move |request| {
        if request == 0 {
            create_record("accepted.txt", "first_ollama_call")
        } else {
            // The server has fully received the next request. Cancel before
            // returning a valid response; no sleep or timing threshold.
            cancellation.store(true, Ordering::SeqCst);
            create_record("late.txt", "late_ollama_call")
        }
    });
    let mut source = OllamaDecisionSource::with_streaming_endpoint("test-model", 3, address);
    let result = run_goal_turn_with_budget(&mut session, task_id, turn_id, goal, 3, &mut source)
        .expect("record the cancellation");
    stop.send(()).expect("stop the request recorder");
    let requests = server.join().expect("join the local Ollama fixture");

    assert_eq!(requests.len(), 2);
    assert!(requests
        .iter()
        .all(|request| request_json(request)["stream"] == true));
    assert_eq!(result.stop_reason(), GoalTurnStopReason::Cancelled);
    assert!(result.outcome().is_none());
    assert_eq!(
        fs::read_to_string(workspace.path().join("accepted.txt")).unwrap(),
        "synthetic report"
    );
    assert!(!workspace.path().join("late.txt").exists());
    let task = session.get_task(task_id).unwrap();
    assert_eq!(
        task.get_turn(turn_id).unwrap().state(),
        TurnState::Cancelled
    );
    let activity = task.activity_history();
    assert_eq!(activity.len(), 2);
    assert_eq!(activity[0].summary().kind(), TaskActivityKind::FileCreated);
    assert_eq!(
        activity[0].tool_call_id().unwrap().as_str(),
        "first_ollama_call"
    );
    assert_eq!(activity[1].summary().kind(), TaskActivityKind::Cancelled);
    assert!(activity[1].tool_call_id().is_none());
}

#[test]
fn ollama_streaming_opt_in_keeps_configured_profile_endpoints_non_streaming() {
    let (address, server) = mock_server(vec![ok(complete_task_response("done"))]);
    let endpoint = format!("http://{address}/api/chat");
    let mut source = OllamaDecisionSource::with_profile_endpoint("test-model", 1, endpoint);

    let action = source.choose_action("Finish the requested task", &[]);
    let requests = server.join().expect("join Ollama mock server");

    assert_eq!(
        action,
        WorkspaceAction::Complete {
            result: "done".to_owned()
        }
    );
    assert_eq!(requests.len(), 1);
    assert_eq!(request_json(&requests[0])["stream"], false);
}

#[test]
fn ollama_streaming_rejects_malformed_records_length_and_events_after_completion() {
    assert_stream_fails_closed("not json\n".to_owned());

    let truncated_by_model = ndjson(&[
        json!({
            "message": {
                "role": "assistant",
                "tool_calls": [{
                    "function": {
                        "name": "complete_task",
                        "arguments": {"result": "incomplete"}
                    }
                }]
            },
            "done": false
        }),
        json!({
            "message": {"role": "assistant", "content": ""},
            "done_reason": "length",
            "done": true
        }),
    ]);
    assert_stream_fails_closed(truncated_by_model);

    let events_after_completion = ndjson(&[
        json!({
            "message": {"role": "assistant", "content": ""},
            "done_reason": "stop",
            "done": true
        }),
        json!({
            "message": {
                "role": "assistant",
                "tool_calls": [{
                    "function": {
                        "name": "complete_task",
                        "arguments": {"result": "late action"}
                    }
                }]
            },
            "done": false
        }),
    ]);
    assert_stream_fails_closed(events_after_completion);
}

#[test]
fn ollama_streaming_enforces_response_and_tool_argument_limits() {
    let oversized_content = "x".repeat(crate::brain::limits::MAX_MODEL_RESPONSE_BYTES);
    let oversized_response = ndjson(&[json!({
        "message": {
            "role": "assistant",
            "content": oversized_content,
            "tool_calls": [{
                "function": {
                    "name": "complete_task",
                    "arguments": {"result": "would complete without the response cap"}
                }
            }]
        },
        "done_reason": "stop",
        "done": true
    })]);
    assert!(oversized_response.len() > crate::brain::limits::MAX_MODEL_RESPONSE_BYTES);
    assert_stream_fails_closed(oversized_response);

    let oversized_result = "x".repeat(crate::brain::limits::MAX_STREAMED_TOOL_ARGUMENT_BYTES);
    let oversized_tool_call = ndjson(&[json!({
        "message": {
            "role": "assistant",
            "tool_calls": [{
                "function": {
                    "name": "complete_task",
                    "arguments": {"result": oversized_result}
                }
            }]
        },
        "done_reason": "stop",
        "done": true
    })]);
    assert_stream_fails_closed(oversized_tool_call);
}

#[test]
fn ollama_streaming_preserves_advertised_extension_actions() {
    let declarations = [json!({
        "type": "function",
        "function": {
            "name": "external_read",
            "description": "Read an external path",
            "parameters": {
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"],
                "additionalProperties": false
            }
        }
    })];
    let body = ndjson(&[
        json!({
            "message": {
                "role": "assistant",
                "tool_calls": [{
                    "function": {
                        "name": "external_read",
                        "arguments": {"path": "ollama.txt"}
                    }
                }]
            },
            "done": false
        }),
        json!({"message": {"role": "assistant", "content": ""}, "done": true}),
    ]);
    let (address, server) = mock_server(vec![ok(body)]);
    let mut source = OllamaDecisionSource::with_streaming_endpoint_and_extensions(
        "test-model",
        1,
        address,
        &declarations,
    );

    assert_eq!(
        source.choose_action("Use the advertised extension", &[]),
        WorkspaceAction::Extension {
            name: "external_read".to_owned(),
            arguments: json!({"path": "ollama.txt"})
        }
    );

    let requests = server.join().expect("join Ollama mock server");
    assert!(request_json(&requests[0])["tools"]
        .as_array()
        .expect("tool definitions")
        .iter()
        .any(|tool| tool["function"]["name"] == "external_read"));
}

#[test]
fn ollama_failure_markers_override_complete_looking_tool_calls() {
    let call = json!({"function":{"name":"create_file","arguments":{
        "path":"must-not-exist.txt","contents":"blocked"
    }}});
    let response = json!({
        "done":true, "done_reason":"stop",
        "message":{"role":"assistant","tool_calls":[call.clone()]}
    });
    let tools = all_advertised_tools();
    let complete = response.to_string();
    assert!(parse_model_response(complete.as_bytes(), &tools).is_ok());
    assert!(parse_model_plan_response(complete.as_bytes(), 1, &tools).is_ok());
    let streamed = ndjson(&[
        json!({"done":false, "message":{"role":"assistant","tool_calls":[call]}}),
        json!({"done":true,"done_reason":"stop","message":{"role":"assistant","tool_calls":[]},"error":"private-ollama-error"}),
    ]);
    let ordinary = [
        ("error", json!("private-ollama-error")),
        ("done", json!(false)),
        ("done_reason", json!("length")),
    ]
    .map(|(field, value)| {
        let mut rejected = response.clone();
        rejected[field] = value;
        let rejected = rejected.to_string();
        assert!(parse_model_plan_response(rejected.as_bytes(), 1, &tools).is_err());
        (false, rejected)
    });
    for (stream, body) in ordinary.into_iter().chain([(true, streamed)]) {
        let (address, stop, server) = mock_server_recording_until_stopped(ok(body));
        let workspace = TempDir::new();
        let (result, session, task_id, turn_id) = in_workspace(workspace.path(), || {
            let (mut session, task_id, turn_id) = running_turn();
            let mut source = if stream {
                OllamaDecisionSource::with_streaming_endpoint("test-model", 2, address)
            } else {
                OllamaDecisionSource::with_endpoint("test-model", 2, address)
            };
            let result = run_goal_turn_with_budget(
                &mut session,
                task_id,
                turn_id,
                "Reject invalid Ollama completion",
                2,
                &mut source,
            )
            .expect("failure is recorded in the turn");
            (result, session, task_id, turn_id)
        });
        stop.send(()).expect("stop request recorder");
        let requests = server.join().expect("join Ollama fixture");
        assert_eq!(result.stop_reason(), GoalTurnStopReason::ActionFailed);
        assert_failed_turn(&result, &session, task_id, turn_id);
        assert!(!workspace.path().join("must-not-exist.txt").exists());
        assert_eq!(requests.len(), 1);
        assert_eq!(request_body(&requests[0])["stream"], stream);
        assert!(!format!("{result:?}").contains("private-ollama-error"));
    }
}
