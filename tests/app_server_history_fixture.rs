//! Non-installed stdio acceptance for host-bound, metadata-only task history.

mod app_server_support;
#[path = "../src/bin/krypper-app-server/wire.rs"]
mod wire;

use krypper::frontend::{FrontendProtocol, TASK_HISTORY_CAPABILITY};
use krypper::streaming::{EventSink, StreamEmitter, StreamEnvelope, StreamEvent};
use krypper::task_lifecycle::{TaskSession, TaskState};
use serde::Deserialize;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::io;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryRequest {
    request_id: u32,
    method: String,
    version: u16,
}

#[derive(Default)]
struct PageSink(Vec<StreamEvent>);

impl EventSink for PageSink {
    type Error = Infallible;

    fn send(&mut self, event: &StreamEnvelope) -> Result<(), Self::Error> {
        // Envelope sequence is emitter-local, not an authoritative history position.
        self.0.push(event.event.clone());
        Ok(())
    }
}

fn serve_fixture() -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut session = TaskSession::new();
    let task = session.create_task("SYNTHETIC_HISTORY_PRIVATE_GOAL");
    let task_id = task.id();
    task.transition(TaskState::Running).unwrap();
    task.create_turn().unwrap();
    let other = session.create_task("OTHER_SYNTHETIC_HISTORY_TASK");
    other.transition(TaskState::Running).unwrap();
    // Check in-memory state without requiring a platform workspace backend.
    let before = session.snapshot();

    let mut after = None;
    // The fixture serves at most two frames. Cursor ownership and page bounds
    // stay with the host; this is not a public cursor or session protocol.
    for _ in 0..2 {
        let wire::Frame::Complete(frame) = wire::read_request(&mut input)? else {
            return wire::write_reply(output, &json!({"request_id":null,"error":"invalid_frame"}));
        };
        let Ok(request) = serde_json::from_slice::<HistoryRequest>(&frame) else {
            return wire::write_reply(
                output,
                &json!({"request_id":null,"error":"invalid_request"}),
            );
        };
        let id = request.request_id;
        if request.method != "history" {
            return wire::write_reply(
                output,
                &json!({"request_id":id,"error":"method_not_supported"}),
            );
        }
        let Ok(protocol) =
            FrontendProtocol::negotiate(request.version, &[TASK_HISTORY_CAPABILITY], &[])
        else {
            return wire::write_reply(
                output,
                &json!({"request_id":id,"error":"unsupported_version"}),
            );
        };
        let mut sink = StreamEmitter::new(PageSink::default());
        let progress = protocol
            .prepare_task_history(&session, task_id, after, 1)
            .unwrap()
            .deliver(&mut sink)
            .unwrap();
        let events = sink.into_inner().0;
        let expected_task_id = task_id.to_string();
        assert!(events.iter().all(|event| {
            matches!(event, StreamEvent::TaskLifecycleChanged { task_id: id, .. } if id == &expected_task_id)
        }));
        wire::write_reply(
            &mut output,
            &json!({"request_id":id,"events":events,"has_more":progress.has_more}),
        )?;
        after = Some(progress.acknowledged);
    }
    assert_eq!(session.snapshot(), before);
    Ok(())
}

fn exchange(input: &[u8]) -> Vec<Value> {
    let output = app_server_support::exchange(
        std::env::current_exe().expect("locate fixture executable"),
        &["--fixture-child"],
        input,
        false,
    );
    let text = std::str::from_utf8(&output).unwrap();
    assert!(text.ends_with('\n'));
    assert!(!text.contains("SYNTHETIC_HISTORY_PRIVATE_GOAL"));
    assert!(!text.contains("OTHER_SYNTHETIC_HISTORY_TASK"));
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn main() -> io::Result<()> {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--fixture-child")
    {
        return serve_fixture();
    }

    let pages = exchange(b"{\"request_id\":1,\"method\":\"history\",\"version\":1}\n{\"request_id\":2,\"method\":\"history\",\"version\":1}\n");
    assert_eq!(pages.len(), 2);
    let mut task_id = None;
    for (index, page) in pages.iter().enumerate() {
        let position = index + 1;
        assert_eq!(page["request_id"], position);
        assert_eq!(page["has_more"], index == 0);
        assert!(page.get("cursor").is_none());
        let events = page["events"].as_array().unwrap();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event["type"], "task_lifecycle_changed");
        assert_eq!(event["history_position"], position);
        assert!(event.get("sequence").is_none());
        assert_eq!(
            event["transition"]["type"],
            if index == 0 { "task" } else { "turn_created" }
        );
        let id = uuid::Uuid::parse_str(event["task_id"].as_str().unwrap()).unwrap();
        assert_eq!(*task_id.get_or_insert(id), id);
    }

    for field in ["task_id", "cursor", "limit"] {
        let input =
            format!("{{\"request_id\":3,\"method\":\"history\",\"version\":1,\"{field}\":1}}\n");
        assert_eq!(
            exchange(input.as_bytes()),
            [json!({"request_id":null,"error":"invalid_request"})]
        );
    }
    assert_eq!(
        exchange(b"{\"request_id\":4,\"method\":\"history\",\"version\":2}\n"),
        [json!({"request_id":4,"error":"unsupported_version"})]
    );
    assert_eq!(
        exchange(b"{\"request_id\":5,\"method\":\"cancel\",\"version\":1}\n"),
        [json!({"request_id":5,"error":"method_not_supported"})]
    );
    println!("App Server native stdio: host-bound synthetic history pagination verified");
    Ok(())
}
