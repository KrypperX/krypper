//! Exercise production provider decoders through the existing CLI JSONL sink.

use super::{drive_text_source, drive_text_source_to_outputs, TestTaskOutput};
use crate::agent_loop::WorkspaceObservation;
use crate::brain::{
    AdapterId, ModelDecisionSource, OllamaDecisionSource, OpenAiCompatibleDecisionSource,
    OpenAiCompatibleProvider, ResponsesDecisionSource, ResponsesProvider,
};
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
    completion_with_usage(Value::Null)
}

fn completion_with_usage(usage: Value) -> String {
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
            json!({"response":{"status":"completed", "usage": usage}}),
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

#[test]
fn responses_final_usage_reaches_the_cli_only_after_accepted_completion() {
    for (opt_in, completed) in [(true, true), (false, true), (true, false)] {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let mut stream = accept(&listener);
            stream.set_nonblocking(false).unwrap();
            stream.set_read_timeout(Some(WAIT)).unwrap();
            stream.set_write_timeout(Some(WAIT)).unwrap();
            assert_eq!(read_request(&mut stream)["stream"], true);
            let mut body = text_frame("preview");
            if completed {
                body.push_str(&completion_with_usage(json!({
                    "input_tokens": 12, "output_tokens": 0, "total_tokens": 12
                })));
            } else {
                body.push_str(&frame(
                    "response.incomplete",
                    json!({
                        "response":{"status":"incomplete", "usage":{"input_tokens":42}}
                    }),
                ));
            }
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        });
        let model = ResponsesDecisionSource::with_endpoint(
            "fixture-model",
            ResponsesProvider::OpenAi,
            "fixture-only-key",
            1,
            endpoint,
        );
        let mut source = ModelDecisionSource::from_source_for_test(AdapterId::RESPONSES, model);
        if opt_in {
            source.enable_final_token_usage();
        }
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let (run, _, task, _) = drive_text_source_to_outputs(
            source,
            true,
            None,
            true,
            true,
            TestTaskOutput {
                stdout: &mut stdout,
                stderr: &mut stderr,
                usage_route: opt_in.then_some(("openai", "fixture-model")),
                model_usage_jsonl: false,
                task_start_event: true,
                cancellation: None,
            },
        );
        server.join().unwrap();
        let run = run.expect("task reaches an outcome");
        let mut reader =
            JsonlEventReader::new(stdout.as_slice(), NonZeroUsize::new(FRAME_LIMIT).unwrap());
        let (mut saw_text, mut reports, mut outcome) = (false, 0, None);
        while let Some(envelope) = reader.next_event().unwrap() {
            match envelope.event {
                StreamEvent::TextDelta { text, .. } if text == "preview" => saw_text = true,
                StreamEvent::TaskModelUsageFinal {
                    task_id,
                    turn_id,
                    provider,
                    model,
                    decision,
                    attempt,
                    prompt_tokens,
                    completion_tokens,
                    total_tokens,
                    ..
                } => {
                    assert!(saw_text && outcome.is_none());
                    assert_eq!(
                        (task_id, turn_id),
                        (task.to_string(), run.turn_id.to_string())
                    );
                    assert_eq!(
                        (provider.as_str(), model.as_str(), decision, attempt),
                        ("openai", "fixture-model", 1, 1)
                    );
                    assert_eq!(
                        (prompt_tokens, completion_tokens, total_tokens),
                        (Some(12), Some(0), Some(12))
                    );
                    reports += 1;
                }
                StreamEvent::TaskOutcome {
                    outcome: terminal, ..
                } => outcome = Some(terminal),
                _ => {}
            }
        }
        assert!(saw_text);
        assert_eq!(reports, usize::from(opt_in && completed));
        assert_eq!(
            outcome,
            Some(if completed {
                TaskInvocationOutcome::Succeeded
            } else {
                TaskInvocationOutcome::Failed
            })
        );
    }
}

#[test]
fn compatible_final_token_reports_remain_distinct_from_missing_data_and_failure() {
    verify_compatible_final_token_reports(
        OpenAiCompatibleProvider::Groq,
        "groq",
        "openai/gpt-oss-120b",
    );
}

#[test]
fn nvidia_nim_final_token_reports_use_the_explicit_cli_route_without_streaming() {
    verify_compatible_final_token_reports(
        OpenAiCompatibleProvider::NvidiaNim,
        "nvidia_nim",
        "nvidia/fixture-model",
    );
}

fn verify_compatible_final_token_reports(
    route: OpenAiCompatibleProvider,
    selector: &'static str,
    model_id: &'static str,
) {
    use crate::cli::task::options::parse_task_arguments;
    use std::ffi::OsString;

    let flags = [
        "--json",
        "--task-model-usage-events",
        "--provider",
        selector,
        "--model",
        model_id,
    ]
    .map(OsString::from);
    let arguments = parse_task_arguments(&flags).expect("typed usage accepts the built-in route");
    let usage_route = arguments.final_usage_route();
    assert_eq!(usage_route, Some((selector, model_id)));

    const KEY: &str = "synthetic-local-test-key";
    const ERROR_MARKER: &str = "fixture-private-provider-error";
    #[derive(Clone, Copy)]
    enum SecondReply {
        ReportedZero,
        OmittedUsage,
        Rejected,
    }
    for second in [
        SecondReply::ReportedZero,
        SecondReply::OmittedUsage,
        SecondReply::Rejected,
    ] {
        let second_has_usage = matches!(second, SecondReply::ReportedZero);
        let second_rejected = matches!(second, SecondReply::Rejected);
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let server = thread::spawn(move || {
            let calls = [
                (
                    "list_directory",
                    json!({"path":"."}),
                    Some(json!({
                        "prompt_tokens": 7,
                        "completion_tokens": 3,
                        "total_tokens": 10,
                        "prompt_tokens_details":{"cached_tokens":0},
                        "completion_tokens_details":{"reasoning_tokens":2},
                    })),
                ),
                (
                    "complete_task",
                    json!({"result":"fixture-completed"}),
                    second_has_usage.then(|| json!({"completion_tokens":0})),
                ),
            ];
            for (index, (name, arguments, usage)) in calls.into_iter().enumerate() {
                let mut stream = accept(&listener);
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(WAIT)).unwrap();
                stream.set_write_timeout(Some(WAIT)).unwrap();
                let request = read_request(&mut stream);
                assert_eq!(request["model"], model_id);
                assert_eq!(request["stream"], false);
                if route == OpenAiCompatibleProvider::NvidiaNim {
                    assert_eq!(request["tool_choice"], "auto");
                    assert!(request.get("parallel_tool_calls").is_none());
                    assert!(request.get("n").is_none());
                }
                assert!(request["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tool| { tool["function"]["name"] == name }));
                if index == 1 && second_rejected {
                    // Even if a rejected HTTP response contains a usage-like
                    // field, it is not a completed provider decision.
                    let response = json!({
                        "error": {"message": ERROR_MARKER},
                        "usage": {"prompt_tokens": 999, "completion_tokens": 999, "total_tokens": 1998},
                    })
                    .to_string();
                    write!(stream, "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
                    continue;
                }
                let mut response = json!({
                    "choices":[{
                        "finish_reason":"tool_calls",
                        "message":{"role":"assistant","tool_calls":[{
                            "id":"private-fixture-call",
                            "type":"function",
                            "function":{"name":name,"arguments":arguments.to_string()}
                        }]}
                    }]
                });
                if let Some(usage) = usage {
                    response["usage"] = usage;
                }
                let response = response.to_string();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
            }
        });

        let model =
            OpenAiCompatibleDecisionSource::with_endpoint(model_id, route, KEY, 2, endpoint);
        let source = ModelDecisionSource::from_source_for_test(AdapterId::OPENAI_COMPATIBLE, model);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let (run, _, task, workspace) = drive_text_source_to_outputs(
            source,
            false,
            None,
            true,
            true,
            TestTaskOutput {
                stdout: &mut stdout,
                stderr: &mut stderr,
                usage_route,
                model_usage_jsonl: false,
                task_start_event: true,
                cancellation: None,
            },
        );
        server.join().expect("bounded compatible fixture completed");
        let run = run.expect("CLI task runner records a terminal outcome");
        assert_eq!(run.actions_taken, 2);
        assert!(run
            .turn_results
            .iter()
            .flat_map(|result| result.observations())
            .any(|observation| matches!(
                observation,
                WorkspaceObservation::DirectoryListed { .. }
            )));
        assert!(std::fs::read_dir(workspace.path())
            .unwrap()
            .next()
            .is_none());
        let task = task.to_string();
        let turn = run.turn_id.to_string();
        let mut reader =
            JsonlEventReader::new(stdout.as_slice(), NonZeroUsize::new(FRAME_LIMIT).unwrap());
        let (mut started, mut finished, mut sequence) = (false, false, 0);
        let mut samples = Vec::new();
        while let Some(envelope) = reader.next_event().unwrap() {
            sequence += 1;
            assert_eq!(envelope.sequence, sequence);
            assert!(!finished, "outcome must be the last frame");
            match envelope.event {
                StreamEvent::TurnStarted { task_id, turn_id } => {
                    assert!(!started);
                    assert_eq!((task_id, turn_id), (task.clone(), turn.clone()));
                    started = true;
                }
                StreamEvent::TaskModelUsageFinal {
                    task_id,
                    turn_id,
                    decision,
                    attempt,
                    provider,
                    model,
                    prompt_tokens,
                    completion_tokens,
                    total_tokens,
                    cached_prompt_tokens,
                    reasoning_completion_tokens,
                } => {
                    assert!(started);
                    assert_eq!((task_id, turn_id), (task.clone(), turn.clone()));
                    assert_eq!(
                        (provider.as_str(), model.as_str(), attempt),
                        (selector, model_id, 1)
                    );
                    samples.push((
                        decision,
                        prompt_tokens,
                        completion_tokens,
                        total_tokens,
                        cached_prompt_tokens,
                        reasoning_completion_tokens,
                    ));
                }
                StreamEvent::TaskOutcome {
                    task_id,
                    turn_id,
                    outcome,
                } => {
                    assert_eq!((task_id, turn_id), (task.clone(), turn.clone()));
                    let expected_outcome = if second_rejected {
                        TaskInvocationOutcome::Failed
                    } else {
                        TaskInvocationOutcome::Succeeded
                    };
                    assert_eq!(outcome, expected_outcome);
                    finished = true;
                }
                _ => {}
            }
        }
        assert!(started && finished);
        let mut expected = vec![(1, Some(7), Some(3), Some(10), Some(0), Some(2))];
        if second_has_usage {
            expected.push((2, None, Some(0), None, None, None));
        }
        assert_eq!(samples, expected);
        let raw = String::from_utf8(stdout).unwrap();
        // Typed Option fields cannot distinguish an absent key from null.
        let second_wire_sample = raw
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|event| event["type"] == "task_model_usage_final" && event["decision"] == 2);
        if second_has_usage {
            let event = second_wire_sample.expect("decision two emitted a raw usage envelope");
            let fields = event.as_object().unwrap();
            assert_eq!(
                fields.get("completion_tokens").and_then(Value::as_u64),
                Some(0)
            );
            for absent in [
                "prompt_tokens",
                "total_tokens",
                "cached_prompt_tokens",
                "reasoning_completion_tokens",
            ] {
                assert!(
                    !fields.contains_key(absent),
                    "{absent} must be absent, not null"
                );
            }
        } else {
            assert!(second_wire_sample.is_none());
        }
        for forbidden in [
            KEY,
            "private-fixture-call",
            "fixture-completed",
            "render the provider preview",
            ERROR_MARKER,
        ] {
            assert!(!raw.contains(forbidden));
        }
        assert!(!String::from_utf8(stderr).unwrap().contains(KEY));
    }
}

#[test]
fn native_ollama_final_token_reports_use_the_existing_cli_event_sink() {
    const MODEL: &str = "fixture:8b";
    const PROVIDER_DETAIL: &str = "private-ollama-fixture-note";
    for streaming in [false, true] {
        for (opt_in, rejected) in [(true, false), (true, true), (false, false)] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let server = thread::spawn(move || {
                for index in 0..2 {
                    let mut stream = accept(&listener);
                    stream.set_nonblocking(false).unwrap();
                    stream.set_read_timeout(Some(WAIT)).unwrap();
                    stream.set_write_timeout(Some(WAIT)).unwrap();
                    let request = read_request(&mut stream);
                    assert_eq!(request["model"], MODEL);
                    assert_eq!(request["stream"], streaming);
                    let call = if index == 0 {
                        json!({
                            "function": {"name":"list_directory","arguments":{"path":"."}}
                        })
                    } else {
                        json!({
                            "function": {"name":"complete_task","arguments":{"result":"done"}}
                        })
                    };
                    let mut terminal = if index == 0 {
                        json!({"done":true,"prompt_eval_count":0,"eval_count":4})
                    } else {
                        json!({"done":true,"prompt_eval_count":-1,"eval_count":"unknown"})
                    };
                    terminal["fixture_note"] = json!(PROVIDER_DETAIL);
                    if index == 1 && rejected {
                        terminal["done_reason"] = json!("length");
                        terminal["prompt_eval_count"] = json!(91);
                    }
                    let (body, mime) = if streaming {
                        let partial = json!({
                            "done":false,
                            "prompt_eval_count":99,
                            "eval_count":98,
                            "message":{"role":"assistant","tool_calls":[call]}
                        });
                        terminal["message"] = json!({"role":"assistant","content":""});
                        (format!("{partial}\n{terminal}\n"), "application/x-ndjson")
                    } else {
                        terminal["message"] = json!({"role":"assistant","tool_calls":[call]});
                        (terminal.to_string(), "application/json")
                    };
                    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                }
            });
            let provider = if streaming {
                OllamaDecisionSource::with_streaming_endpoint(MODEL, 2, address)
            } else {
                OllamaDecisionSource::with_endpoint(MODEL, 2, address)
            };
            let source = ModelDecisionSource::from_source_for_test(AdapterId::OLLAMA, provider);
            assert!(source.supports_final_token_usage());
            assert!(
                !source.supports_token_usage(),
                "legacy diagnostic remains compatible-only"
            );
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let (run, _, task, _workspace) = drive_text_source_to_outputs(
                source,
                false,
                None,
                true,
                true,
                TestTaskOutput {
                    stdout: &mut stdout,
                    stderr: &mut stderr,
                    usage_route: opt_in.then_some(("ollama", MODEL)),
                    model_usage_jsonl: false,
                    task_start_event: true,
                    cancellation: None,
                },
            );
            server.join().unwrap();
            let run = run.expect("CLI records a terminal outcome");
            let mut reader =
                JsonlEventReader::new(stdout.as_slice(), NonZeroUsize::new(FRAME_LIMIT).unwrap());
            let mut reports = 0;
            let mut started = false;
            let mut outcome = None;
            while let Some(frame) = reader.next_event().unwrap() {
                assert!(outcome.is_none());
                match frame.event {
                    StreamEvent::TurnStarted { .. } => started = true,
                    StreamEvent::TaskModelUsageFinal {
                        task_id,
                        turn_id,
                        decision,
                        attempt,
                        provider,
                        model,
                        prompt_tokens,
                        completion_tokens,
                        total_tokens,
                        cached_prompt_tokens,
                        reasoning_completion_tokens,
                    } => {
                        assert!(started);
                        assert_eq!(
                            (task_id, turn_id),
                            (task.to_string(), run.turn_id.to_string())
                        );
                        assert_eq!((decision, attempt), (1, 1));
                        assert_eq!((provider.as_str(), model.as_str()), ("ollama", MODEL));
                        assert_eq!((prompt_tokens, completion_tokens), (Some(0), Some(4)));
                        assert_eq!(
                            (
                                total_tokens,
                                cached_prompt_tokens,
                                reasoning_completion_tokens
                            ),
                            (None, None, None)
                        );
                        reports += 1;
                    }
                    StreamEvent::TaskOutcome {
                        outcome: result, ..
                    } => outcome = Some(result),
                    _ => {}
                }
            }
            assert_eq!(reports, usize::from(opt_in));
            assert_eq!(
                outcome,
                Some(if rejected {
                    TaskInvocationOutcome::Failed
                } else {
                    TaskInvocationOutcome::Succeeded
                })
            );
            assert!(started);
            let stdout = String::from_utf8(stdout).unwrap();
            let stderr = String::from_utf8(stderr).unwrap();
            assert!(!stdout.contains(PROVIDER_DETAIL));
            assert!(!stderr.contains(PROVIDER_DETAIL));
            assert!(!stderr.contains("KRYPPER_MODEL_USAGE "));
            if opt_in {
                let event = stdout
                    .lines()
                    .map(|line| serde_json::from_str::<Value>(line).unwrap())
                    .find(|event| event["type"] == "task_model_usage_final")
                    .expect("a raw usage event was published");
                for field in [
                    "total_tokens",
                    "cached_prompt_tokens",
                    "reasoning_completion_tokens",
                ] {
                    assert!(!event.as_object().unwrap().contains_key(field), "{field}");
                }
            }
        }
    }
}
