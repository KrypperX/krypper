//! Groq native Chat Completions decision-stream integration.

use super::super::*;
use crate::agent_loop::{run_goal_turn_with_budget, GoalTurnStopReason, WorkspaceObservation};
use crate::brain::{OpenAiCompatibleDecisionSource, OpenAiCompatibleProvider};
use crate::task_lifecycle::{TaskSession, TaskState, TurnState};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;

fn tool_delta(name: &str, arguments: Value, id: Option<&str>) -> String {
    let mut call = json!({
        "index": 0,
        "type": "function",
        "function": {"name":name,"arguments":arguments.to_string()}
    });
    if let Some(id) = id {
        call["id"] = Value::String(id.to_owned());
    }
    format!(
        "data: {}\n\n",
        json!({"choices":[{"index":0,"delta":{"tool_calls":[call]},"finish_reason":null}]})
    )
}

fn terminal_tool_finish() -> &'static str {
    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n"
}

fn complete_stream(
    name: &str,
    arguments: Value,
    id: &str,
    provider: OpenAiCompatibleProvider,
) -> String {
    let terminal = if provider == OpenAiCompatibleProvider::DeepSeek {
        let usage = json!({"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5});
        let payload = json!({
            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
            "usage": usage,
        });
        format!("data: {payload}\n\n")
    } else {
        terminal_tool_finish().to_owned()
    };
    format!(
        "{}{terminal}data: [DONE]\n\n",
        tool_delta(name, arguments, Some(id)),
    )
}

fn running_workspace_turn(workspace: &TempDir) -> (TaskSession, uuid::Uuid, uuid::Uuid) {
    let mut session = TaskSession::new_in_workspace(workspace.path()).expect("bind workspace");
    let task = session.create_task("Create a file only after a complete provider stream");
    task.transition(TaskState::Running).expect("start task");
    let task_id = task.id();
    let turn_id = task.create_turn().expect("create turn");
    task.transition_turn(turn_id, TurnState::Running)
        .expect("start turn");
    (session, task_id, turn_id)
}

#[test]
fn incomplete_or_corrupt_create_file_stream_fails_without_file_effects_or_retry() {
    let name = "must-not-exist.txt";
    let prefix = format!(
        "{}{}",
        tool_delta(
            "create_file",
            json!({"path":name,"contents":"partial stream must not execute"}),
            Some("call_incomplete"),
        ),
        terminal_tool_finish()
    );
    let groq_usage_conflict = json!({
        "choices": [],
        "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5},
        "x_groq": {"usage": {"prompt_tokens": 3, "completion_tokens": 3, "total_tokens": 6}}
    });
    let groq_metadata_error = json!({
        "choices": [],
        "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5},
        "x_groq": {"error": {"code": "server_error"}}
    });
    for (scenario, body) in [
        ("missing DONE", prefix.clone()),
        (
            "error before DONE",
            format!(
                "{prefix}data: {{\"error\":{{\"code\":\"server_error\"}}}}\n\ndata: [DONE]\n\n"
            ),
        ),
        (
            "truncated field after DONE",
            format!("{prefix}data: [DONE]\n\ndata: {{"),
        ),
        (
            "conflicting usage in the terminal chunk",
            format!("{prefix}data: {groq_usage_conflict}\n\ndata: [DONE]\n\n"),
        ),
        (
            "provider metadata error in the usage chunk",
            format!("{prefix}data: {groq_metadata_error}\n\ndata: [DONE]\n\n"),
        ),
    ] {
        let (address, stop_server, server) = mock_server_recording_until_stopped(ok(body));
        let workspace = TempDir::new();
        let (mut session, task_id, turn_id) = running_workspace_turn(&workspace);
        let mut source = OpenAiCompatibleDecisionSource::with_streaming_endpoint_for_test(
            "openai/gpt-oss-120b",
            OpenAiCompatibleProvider::Groq,
            "local-groq-test-key",
            2,
            format!("http://{address}/openai/v1/chat/completions"),
        );
        let result = run_goal_turn_with_budget(
            &mut session,
            task_id,
            turn_id,
            "Create a marker file",
            2,
            &mut source,
        );
        stop_server.send(()).expect("stop Groq request recording");
        let requests = server.join().expect("join Groq request recorder");
        let result = result.expect("provider failure is recorded in the turn");
        assert_eq!(
            result.stop_reason(),
            GoalTurnStopReason::ActionFailed,
            "{scenario}"
        );
        assert_failed_turn(&result, &session, task_id, turn_id);
        assert!(!workspace.path().join(name).exists(), "{scenario}");
        assert_eq!(requests.len(), 1, "unexpected replay after {scenario}");
        assert_eq!(request_body(&requests[0])["stream"], true, "{scenario}");
        assert!(source.take_token_usage().is_none(), "{scenario}");
    }
}

#[test]
fn invalid_deepseek_stream_never_runs_or_retries_the_action() {
    let name = "must-not-exist.txt";
    let prefix = tool_delta(
        "create_file",
        json!({"path": name, "contents": "do not execute"}),
        Some("call_deepseek"),
    );
    for (scenario, usage, done) in [
        (
            "missing DONE",
            json!({"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}),
            "",
        ),
        (
            "inconsistent usage",
            json!({"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 6}),
            "data: [DONE]\n\n",
        ),
        ("missing usage fields", json!({}), "data: [DONE]\n\n"),
        (
            "truncated field after DONE",
            json!({"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}),
            "data: [DONE]\n\ndata: {",
        ),
    ] {
        let terminal = json!({
            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
            "usage": usage,
        });
        let body = format!("{prefix}data: {terminal}\n\n{done}");
        let (address, stop_server, server) = mock_server_recording_until_stopped(ok(body));
        let workspace = TempDir::new();
        let (mut session, task_id, turn_id) = running_workspace_turn(&workspace);
        let mut source = OpenAiCompatibleDecisionSource::with_streaming_endpoint_for_test(
            "deepseek-flash",
            OpenAiCompatibleProvider::DeepSeek,
            "local-fixture-key",
            2,
            format!("http://{address}/chat/completions"),
        );
        let result = run_goal_turn_with_budget(
            &mut session,
            task_id,
            turn_id,
            "Create a marker file",
            2,
            &mut source,
        );
        stop_server.send(()).unwrap();
        let requests = server.join().unwrap();
        let result = result.unwrap();
        assert_failed_turn(&result, &session, task_id, turn_id);
        assert!(!workspace.path().join(name).exists(), "{scenario}");
        assert_eq!(requests.len(), 1, "{scenario}");
        assert_eq!(request_body(&requests[0])["stream"], true, "{scenario}");
        assert!(source.take_token_usage().is_none(), "{scenario}");
    }
}

#[test]
fn complete_stream_dispatches_the_same_validated_workspace_action() {
    for (model, provider) in [
        ("openai/gpt-oss-120b", OpenAiCompatibleProvider::Groq),
        ("deepseek-flash", OpenAiCompatibleProvider::DeepSeek),
    ] {
        let name = "stream-result.txt";
        let contents = "created only after terminal stream validation";
        let (address, server) = mock_server(vec![
            ok(complete_stream(
                "create_file",
                json!({"path":name,"contents":contents}),
                "call_create",
                provider,
            )),
            ok(complete_stream(
                "complete_task",
                json!({"result":"created the validated file"}),
                "call_finish",
                provider,
            )),
        ]);
        let workspace = TempDir::new();
        let (result, session, task_id, turn_id) = {
            let (mut session, task_id, turn_id) = running_workspace_turn(&workspace);
            let mut source = OpenAiCompatibleDecisionSource::with_streaming_endpoint_for_test(
                model,
                provider,
                "local-fixture-key",
                2,
                format!("http://{address}/v1/chat/completions"),
            );
            let result = run_goal_turn_with_budget(
                &mut session,
                task_id,
                turn_id,
                "Create a marker file",
                2,
                &mut source,
            )
            .expect("run complete provider stream through the task harness");
            (result, session, task_id, turn_id)
        };

        assert_eq!(result.stop_reason(), GoalTurnStopReason::Completed);
        assert_eq!(
            fs::read_to_string(workspace.path().join(name)).expect("read created file"),
            contents
        );
        assert!(matches!(
            result.observations().first(),
            Some(WorkspaceObservation::FileCreated { path, bytes_written })
                if path == &PathBuf::from(name) && *bytes_written == contents.len()
        ));
        let turn = session
            .get_task(task_id)
            .expect("task exists")
            .get_turn(turn_id)
            .expect("turn exists");
        assert_eq!(turn.state(), crate::task_lifecycle::TurnState::Succeeded);
        let requests = server.join().expect("join successful provider fixture");
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|request| {
            let body = request_body(request);
            body["stream"] == true && body["model"] == model
        }));
    }
}

#[test]
fn groq_native_streaming_is_advertised_as_a_provider_capability() {
    let groq = provider_descriptor_by_selector("groq").expect("Groq provider descriptor");
    assert_eq!(
        groq.provider,
        ModelProvider::OpenAiCompatible(OpenAiCompatibleProvider::Groq)
    );
    assert!(groq.native_decision_streaming);
    assert_eq!(
        groq.native_decision_streaming_for_model("openai/gpt-oss-120b"),
        Some(true)
    );
    assert_eq!(
        groq.native_decision_streaming_for_model("another-groq-model"),
        None
    );
}
