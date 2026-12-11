//! Non-installed stdio acceptance for host-bound, metadata-only task history.

mod app_server_support;
#[path = "../src/bin/krypper-app-server/initialization.rs"]
mod initialization;
#[path = "../src/bin/krypper-app-server/wire.rs"]
mod wire;

use initialization::{InitializeRequest, Rejection};
use krypper::frontend::{TASK_HISTORY_CAPABILITY, TASK_SNAPSHOT_CAPABILITY};
use krypper::streaming::{EventSink, StreamEmitter, StreamEnvelope, StreamEvent};
use krypper::task_lifecycle::{TaskSession, TaskState};
use serde::Deserialize;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::io::{self, BufRead, BufReader};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

const HISTORY_ALLOWLIST: &[&str] = &[TASK_HISTORY_CAPABILITY];
const TIMEOUT: Duration = Duration::from_secs(5);

// Routing header only; each accepted method validates its full frame below.
#[derive(Deserialize)]
struct RequestHeader {
    request_id: u32,
    method: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryRequest {
    request_id: u32,
    method: String,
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

    let mut protocol = None;
    let mut after = None;
    // One initialize and two pages at most; clean EOF may detach sooner.
    // Cursor ownership and task identity stay with this synthetic host.
    for _ in 0..3 {
        let frame = match wire::read_request(&mut input)? {
            wire::Frame::Eof => break,
            wire::Frame::Complete(frame) => frame,
            _ => {
                return wire::write_reply(
                    output,
                    &json!({"request_id":null,"error":"invalid_frame"}),
                );
            }
        };
        let invalid = json!({"request_id":null,"error":"invalid_request"});
        let Ok(header) = serde_json::from_slice::<RequestHeader>(&frame) else {
            return wire::write_reply(output, &invalid);
        };
        if header.method == "initialize" {
            let Ok(request) = serde_json::from_slice::<InitializeRequest>(&frame) else {
                return wire::write_reply(output, &invalid);
            };
            let id = request.request_id;
            debug_assert_eq!(request.method, header.method);
            if protocol.is_some() {
                return wire::write_reply(
                    output,
                    &json!({"request_id":id,"error":"already_initialized"}),
                );
            }
            // The synthetic fixture checks required capabilities before
            // version, and retains only the selection for this connection.
            const VERSION_FIRST: bool = false;
            let selected = match request.select::<VERSION_FIRST>(HISTORY_ALLOWLIST) {
                Ok(selected) => selected,
                Err(error) => {
                    let error = match error {
                        Rejection::UnsupportedVersion => "unsupported_version",
                        Rejection::UnsupportedRequiredCapability => {
                            "unsupported_required_capability"
                        }
                    };
                    return wire::write_reply(output, &json!({"request_id":id,"error":error}));
                }
            };
            let capabilities: Vec<_> = selected
                .supports_task_history()
                .then_some(TASK_HISTORY_CAPABILITY)
                .into_iter()
                .collect();
            wire::write_reply(
                &mut output,
                &json!({"request_id":id,"status":"ok","version":selected.version(),"capabilities":capabilities}),
            )?;
            protocol = Some(selected);
            continue;
        }
        let id = header.request_id;
        if header.method != "history" {
            return wire::write_reply(
                output,
                &json!({"request_id":id,"error":"method_not_supported"}),
            );
        }
        let Ok(request) = serde_json::from_slice::<HistoryRequest>(&frame) else {
            return wire::write_reply(output, &invalid);
        };
        debug_assert_eq!(request.method, header.method);
        debug_assert_eq!(request.request_id, id);
        let Some(protocol) = protocol else {
            return wire::write_reply(output, &json!({"request_id":id,"error":"not_initialized"}));
        };
        if !protocol.supports_task_history() {
            return wire::write_reply(
                output,
                &json!({"request_id":id,"error":"history_not_negotiated"}),
            );
        }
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

struct Connection {
    child: Child,
    stdin: Option<ChildStdin>,
    replies: Receiver<io::Result<String>>,
}

impl Connection {
    fn start() -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .arg("--fixture-child")
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("launch native stdio fixture");
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (send, replies) = mpsc::channel();
        thread::spawn(move || {
            let mut stdout = BufReader::new(stdout);
            loop {
                let mut frame = String::new();
                let reply = match stdout.read_line(&mut frame) {
                    Ok(0) => break,
                    Ok(_) => Ok(frame),
                    Err(error) => {
                        let _ = send.send(Err(error));
                        break;
                    }
                };
                if send.send(reply).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin,
            replies,
        }
    }

    fn request(&mut self, request: Value) -> Value {
        wire::write_reply(self.stdin.as_mut().unwrap(), &request).unwrap();
        let reply = self
            .replies
            .recv_timeout(TIMEOUT)
            .expect("stdio fixture reply")
            .unwrap();
        assert!(reply.ends_with('\n'));
        assert!(!reply.contains("SYNTHETIC_HISTORY_PRIVATE_GOAL"));
        assert!(!reply.contains("OTHER_SYNTHETIC_HISTORY_TASK"));
        serde_json::from_str(&reply).unwrap()
    }

    fn finish(mut self, close_stdin: bool) {
        if close_stdin {
            drop(self.stdin.take());
        }
        let deadline = Instant::now() + TIMEOUT;
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "stdio fixture did not exit");
            thread::sleep(Duration::from_millis(5));
        };
        assert!(status.success());
        let mut stderr = Vec::new();
        io::Read::read_to_end(&mut self.child.stderr.take().unwrap(), &mut stderr).unwrap();
        assert!(stderr.is_empty());
        assert!(matches!(
            self.replies.recv_timeout(TIMEOUT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn initialize(connection: &mut Connection, request_id: u32, capabilities: &[&str]) {
    let reply = connection.request(json!({"request_id":request_id,"method":"initialize","version":1,"required_capabilities":capabilities}));
    assert_eq!(
        reply,
        json!({"request_id":request_id,"status":"ok","version":1,"capabilities":capabilities})
    );
}

fn expect_error(mut connection: Connection, request: Value, id: Option<u32>, error: &str) {
    assert_eq!(
        connection.request(request),
        json!({"request_id":id,"error":error})
    );
    connection.finish(false);
}

fn compare_initialize_surfaces() {
    for (fields, probe, fixture, close_fixture_stdin) in [
        (
            json!({"optional_capabilities":[TASK_HISTORY_CAPABILITY,TASK_SNAPSHOT_CAPABILITY]}),
            json!({"request_id":20,"status":"ok","version":1,"capabilities":[]}),
            json!({"request_id":20,"status":"ok","version":1,"capabilities":[TASK_HISTORY_CAPABILITY]}),
            true,
        ),
        (
            json!({"required_capabilities":[TASK_HISTORY_CAPABILITY]}),
            json!({"request_id":20,"status":"error","code":"unsupported_required_capability"}),
            json!({"request_id":20,"status":"ok","version":1,"capabilities":[TASK_HISTORY_CAPABILITY]}),
            true,
        ),
        (
            json!({"required_capabilities":[TASK_SNAPSHOT_CAPABILITY]}),
            json!({"request_id":20,"status":"error","code":"unsupported_required_capability"}),
            json!({"request_id":20,"error":"unsupported_required_capability"}),
            false,
        ),
        (
            json!({"version":2,"required_capabilities":[TASK_SNAPSHOT_CAPABILITY]}),
            json!({"request_id":20,"status":"error","code":"unsupported_version"}),
            json!({"request_id":20,"error":"unsupported_required_capability"}),
            false,
        ),
        (
            json!({"unexpected":true}),
            json!({"request_id":null,"status":"error","code":"invalid_request"}),
            json!({"request_id":null,"error":"invalid_request"}),
            false,
        ),
    ] {
        let mut request = json!({"request_id":20,"method":"initialize","version":1});
        request
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        let mut bytes = Vec::new();
        wire::write_reply(&mut bytes, &request).unwrap();
        let output = app_server_support::exchange(
            env!("CARGO_BIN_EXE_krypper-app-server"),
            &[],
            &bytes,
            false,
        );
        assert_eq!(output.iter().filter(|&&byte| byte == b'\n').count(), 1);
        assert_eq!(serde_json::from_slice::<Value>(&output).unwrap(), probe);
        let mut connection = Connection::start();
        assert_eq!(connection.request(request), fixture);
        connection.finish(close_fixture_stdin);
    }
}

fn main() -> io::Result<()> {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--fixture-child")
    {
        return serve_fixture();
    }

    compare_initialize_surfaces();

    let mut connection = Connection::start();
    // No history bytes are written until this separate correlated reply.
    initialize(&mut connection, 10, &[TASK_HISTORY_CAPABILITY]);
    let pages = [1, 2].map(|id| connection.request(json!({"request_id":id,"method":"history"})));
    connection.finish(false); // the two-page bound also closes with stdin open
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
        let mut connection = Connection::start();
        initialize(&mut connection, 10, &[TASK_HISTORY_CAPABILITY]);
        let mut request = json!({"request_id":3,"method":"history"});
        request[field] = json!(1);
        expect_error(connection, request, None, "invalid_request");
    }
    expect_error(
        Connection::start(),
        json!({"request_id":4,"method":"initialize","version":2}),
        Some(4),
        "unsupported_version",
    );
    let mut connection = Connection::start();
    initialize(&mut connection, 10, &[TASK_HISTORY_CAPABILITY]);
    expect_error(
        connection,
        json!({"request_id":5,"method":"cancel"}),
        Some(5),
        "method_not_supported",
    );

    expect_error(
        Connection::start(),
        json!({"request_id":6,"method":"history"}),
        Some(6),
        "not_initialized",
    );

    let mut connection = Connection::start();
    initialize(&mut connection, 10, &[]);
    expect_error(
        connection,
        json!({"request_id":7,"method":"history"}),
        Some(7),
        "history_not_negotiated",
    );

    let mut connection = Connection::start();
    initialize(&mut connection, 10, &[]);
    expect_error(
        connection,
        json!({"request_id":8,"method":"initialize","version":1,"required_capabilities":[TASK_HISTORY_CAPABILITY]}),
        Some(8),
        "already_initialized",
    );

    expect_error(
        Connection::start(),
        json!({"request_id":12,"method":"initialize","version":1,"required_capabilities":[TASK_SNAPSHOT_CAPABILITY]}),
        Some(12),
        "unsupported_required_capability",
    );

    let mut connection = Connection::start();
    let reply = connection.request(json!({"request_id":9,"method":"initialize","version":1,"optional_capabilities":["unknown",TASK_HISTORY_CAPABILITY]}));
    assert_eq!(
        reply,
        json!({"request_id":9,"status":"ok","version":1,"capabilities":[TASK_HISTORY_CAPABILITY]})
    );
    let page = connection.request(json!({"request_id":11,"method":"history"}));
    assert_eq!(page["request_id"], 11);
    assert_eq!(page["has_more"], true);
    connection.finish(true); // EOF with another page available only detaches

    Connection::start().finish(true); // EOF before initialize: no reply
    println!("App Server native stdio: negotiated host-bound synthetic history and clean detach verified");
    Ok(())
}
