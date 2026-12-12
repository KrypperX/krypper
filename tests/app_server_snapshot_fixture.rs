//! A non-installed child process with a synthetic, host-owned TaskSession.

mod app_server_support;
#[path = "../src/bin/rejentt-app-server/wire.rs"]
mod wire;

use rejentt::frontend::{FrontendProtocol, TASK_SNAPSHOT_CAPABILITY};
use rejentt::task_lifecycle::{TaskSession, TaskState, TurnState};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotRequest {
    request_id: u32,
    method: String,
    version: u16,
}

#[derive(Serialize)]
struct SnapshotMetadata {
    task_id: String,
    state: TaskState,
    latest_turn_state: Option<TurnState>,
    pending_turn_count: usize,
    running_turn_count: usize,
}

fn fixture_reply() -> io::Result<Value> {
    let frame = wire::read_request(io::stdin().lock())?;
    let wire::Frame::Complete(frame) = frame else {
        return Ok(json!({"request_id":null,"error":"invalid_frame"}));
    };
    let Ok(request) = serde_json::from_slice::<SnapshotRequest>(&frame) else {
        return Ok(json!({"request_id":null,"error":"invalid_request"}));
    };
    let id = request.request_id;
    if request.method != "snapshot" {
        return Ok(json!({"request_id":id,"error":"method_not_supported"}));
    }
    let Ok(protocol) =
        FrontendProtocol::negotiate(request.version, &[TASK_SNAPSHOT_CAPABILITY], &[])
    else {
        return Ok(json!({"request_id":id,"error":"unsupported_version"}));
    };
    // Only the host can bind this task. No request field, path, environment
    // variable or existing user task can supply the target or grant access.
    let mut session = TaskSession::new();
    let task = session.create_task("SYNTHETIC_PRIVATE_GOAL");
    let task_id = task.id();
    task.transition(TaskState::Running).unwrap();
    let turn = task.create_turn().unwrap();
    task.transition_turn(turn, TurnState::Running).unwrap();
    task.create_turn().unwrap();
    session.create_task("OTHER_SYNTHETIC_TASK");
    let snapshot = protocol.task_snapshot(&session, task_id).unwrap();
    let metadata = SnapshotMetadata {
        task_id: snapshot.task_id.to_string(),
        state: snapshot.state,
        latest_turn_state: snapshot.latest_turn.map(|turn| turn.state()),
        pending_turn_count: snapshot.pending_turn_count,
        running_turn_count: snapshot.running_turn_count,
    };
    Ok(json!({"request_id":id,"snapshot":metadata}))
}

fn from_child(input: &[u8]) -> Value {
    let output = app_server_support::exchange(
        std::env::current_exe().expect("locate fixture test executable"),
        &["--fixture-child"],
        input,
        false,
    );
    assert_eq!(output.iter().filter(|&&byte| byte == b'\n').count(), 1);
    let text = std::str::from_utf8(&output).unwrap();
    assert!(!text.contains("SYNTHETIC_PRIVATE_GOAL"));
    assert!(!text.contains("OTHER_SYNTHETIC_TASK"));
    serde_json::from_str(text).unwrap()
}

fn main() -> io::Result<()> {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--fixture-child")
    {
        return wire::write_reply(io::stdout().lock(), &fixture_reply()?);
    }
    let result = from_child(b"{\"request_id\":9,\"method\":\"snapshot\",\"version\":1}\n");
    assert_eq!(result["request_id"], 9);
    assert_eq!(result["snapshot"]["state"], "running");
    assert_eq!(result["snapshot"]["latest_turn_state"], "pending");
    assert_eq!(result["snapshot"]["pending_turn_count"], 1);
    assert_eq!(result["snapshot"]["running_turn_count"], 1);
    let id = result["snapshot"]["task_id"].as_str().unwrap();
    assert!(uuid::Uuid::parse_str(id).is_ok());

    assert_eq!(
        from_child(
            b"{\"request_id\":10,\"method\":\"snapshot\",\"version\":1,\"task_id\":\"other\"}\n"
        ),
        json!({"request_id":null,"error":"invalid_request"})
    );
    assert_eq!(
        from_child(b"{\"request_id\":11,\"method\":\"snapshot\",\"version\":2}\n"),
        json!({"request_id":11,"error":"unsupported_version"})
    );
    assert_eq!(
        from_child(b"{\"request_id\":12,\"method\":\"cancel\",\"version\":1}\n"),
        json!({"request_id":12,"error":"method_not_supported"})
    );
    println!("App Server native stdio: host-bound synthetic snapshot and safe rejections verified");
    Ok(())
}
