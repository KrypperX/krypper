//! Exercise the production Responses decoder through the existing CLI JSONL sink.

use super::drive_text_source;
use crate::brain::{AdapterId, ModelDecisionSource, ResponsesDecisionSource, ResponsesProvider};
use crate::streaming::{JsonlEventReader, StreamEvent, TaskInvocationOutcome};
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::num::NonZeroUsize;
use std::sync::mpsc::{self, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(5);
const FRAME_LIMIT: usize = 4096;

fn accept(listener: &TcpListener) -> TcpStream {
    let deadline = Instant::now() + WAIT;
    loop {
        match listener.accept() {
            Ok((stream, _)) => return stream,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "no loopback CLI request");
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("accept fixture request: {error}"),
        }
    }
}

fn read_request(stream: &mut TcpStream) -> Value {
    let mut reader = BufReader::new(stream).take(24 * 1024);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(line.starts_with("POST "));
    let mut body_len = None;
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            if key.eq_ignore_ascii_case("content-length") {
                body_len = Some(value.trim().parse::<usize>().unwrap());
            }
        }
    }
    let n = body_len.expect("request declares length");
    assert!(n <= 16 * 1024);
    let mut body = vec![0; n];
    reader.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

fn frame(event: &str, data: Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

fn text_frame(text: &str) -> String {
    frame(
        "response.output_text.delta",
        json!({
            "type": "response.output_text.delta",
            "output_index": 0,
            "item_id": "message_fixture",
            "content_index": 0,
            "delta": text
        }),
    )
}

fn completion() -> String {
    [
        frame(
            "response.output_item.added",
            json!({"output_index": 1, "item":{
                "type":"function_call", "call_id":"call_fixture", "name":"complete_task"
            }}),
        ),
        frame(
            "response.function_call_arguments.delta",
            json!({
                "output_index": 1, "delta": r#"{"result":"finish-fixture"}"#
            }),
        ),
        frame(
            "response.function_call_arguments.done",
            json!({"output_index": 1}),
        ),
        frame(
            "response.output_item.done",
            json!({"output_index": 1, "item":{
                "type":"function_call", "call_id":"call_fixture", "name":"complete_task"
            }}),
        ),
        frame(
            "response.completed",
            json!({"response":{"status":"completed"}}),
        ),
    ]
    .concat()
}

struct ObservedOutput {
    bytes: Vec<u8>,
    preview_observed: Option<SyncSender<()>>,
}

impl Write for ObservedOutput {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.bytes.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.preview_observed.is_some() {
            let mut reader = JsonlEventReader::new(
                self.bytes.as_slice(),
                NonZeroUsize::new(FRAME_LIMIT).unwrap(),
            );
            if let Some(first) = reader.next_event().expect("first well-formed event") {
                assert!(matches!(first.event,
                    StreamEvent::TextDelta { item_id, text } if item_id == "decision-1" && text == "ก่อน "
                ));
                if let Some(second) = reader.next_event().expect("second well-formed event") {
                    assert!(matches!(second.event,
                        StreamEvent::TextDelta { item_id, text } if item_id == "decision-1" && text == "เสร็จ"
                    ));
                    assert!(reader.next_event().unwrap().is_none());
                    self.preview_observed.take().unwrap().send(()).unwrap();
                }
            }
        }
        Ok(())
    }
}

#[test]
fn responses_text_reaches_cli_jsonl_before_the_provider_completes() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (preview_observed, preview_seen) = mpsc::sync_channel(1);
    let server = thread::spawn(move || {
        let mut stream = accept(&listener);
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        stream.set_write_timeout(Some(WAIT)).unwrap();
        let request = read_request(&mut stream);
        assert_eq!(request["stream"], true);
        let partial = text_frame("ก่อน ") + &text_frame("เสร็จ");
        let final_frames = completion();
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{partial}",
            partial.len() + final_frames.len()).unwrap();
        preview_seen
            .recv_timeout(WAIT)
            .expect("CLI flushes both text events before completion");
        stream.write_all(final_frames.as_bytes()).unwrap();
    });

    let model = ResponsesDecisionSource::with_endpoint(
        "fixture-model",
        ResponsesProvider::OpenAi,
        "synthetic-key",
        1,
        endpoint,
    );
    let source = ModelDecisionSource::from_source_for_test(AdapterId::RESPONSES, model);
    let mut output = ObservedOutput {
        bytes: Vec::new(),
        preview_observed: Some(preview_observed),
    };
    let (result, _, _, _) = drive_text_source(source, true, None, false, true, &mut output);
    server.join().expect("bounded fixture completed");
    result.expect("CLI task completed");
    let mut reader = JsonlEventReader::new(
        output.bytes.as_slice(),
        NonZeroUsize::new(FRAME_LIMIT).unwrap(),
    );
    let mut last = None;
    let mut outcomes = 0;
    let mut text_deltas = 0;
    while let Some(event) = reader.next_event().unwrap() {
        if matches!(event.event, StreamEvent::TextDelta { .. }) {
            text_deltas += 1;
        }
        if matches!(event.event, StreamEvent::TaskOutcome { .. }) {
            outcomes += 1;
        }
        last = Some(event.event);
    }
    assert_eq!(outcomes, 1);
    assert_eq!(text_deltas, 2);
    assert!(matches!(
        last,
        Some(StreamEvent::TaskOutcome {
            outcome: TaskInvocationOutcome::Succeeded,
            ..
        })
    ));
    let raw = String::from_utf8(output.bytes).unwrap();
    assert!(!raw.contains("finish-fixture"));
    assert!(!raw.contains("synthetic-key"));
    assert!(!raw.contains("call_fixture"));
}
