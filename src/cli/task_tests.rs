use super::{
    read_repository_context_json, run_task_with_endpoint, run_task_with_selection_loader,
    TaskCancellationSignal,
};
use crate::task_lifecycle::{TaskSession, TaskState, TurnActivitySummary, TurnOutcome, TurnState};
#[cfg(target_os = "linux")]
use crate::test_support::{lock_environment, RestoreEnvironmentVariable};
use serde_json::{json, Value};
use std::cell::Cell;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Cursor, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::thread::{self, JoinHandle};

#[cfg(unix)]
#[test]
fn task_cancellation_signal_sets_only_its_task_flag() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let cancellation = Arc::new(AtomicBool::new(false));
    let _registration = TaskCancellationSignal::register_for(
        signal_hook::consts::SIGUSR1,
        Arc::clone(&cancellation),
    )
    .expect("register task signal");

    // SAFETY: this test registered SIGUSR1 above; the handler only sets the supplied atomic flag.
    unsafe {
        libc::raise(signal_hook::consts::SIGUSR1);
    }

    assert!(cancellation.load(Ordering::SeqCst));
}

struct TempWorkspace {
    root: PathBuf,
    _directory: crate::test_support::TempDir,
    workspace: PathBuf,
}

impl TempWorkspace {
    fn new() -> Self {
        let root = crate::test_support::TempDir::with_prefix("rejentt-verified-cli-");
        let workspace = root.path().join("workspace");
        fs::create_dir_all(&workspace).expect("create fixture workspace");
        Self {
            root: root.path().to_path_buf(),
            _directory: root,
            workspace: workspace.to_path_buf(),
        }
    }

    fn path(&self) -> &Path {
        &self.workspace
    }
}

#[cfg(target_os = "linux")]
fn create_offline_profile_roots(base: &Path) -> (PathBuf, PathBuf) {
    let toolchain = base.join("trusted-toolchain");
    fs::create_dir_all(toolchain.join("bin")).expect("create toolchain bin");
    for executable in ["cargo", "rustc"] {
        fs::write(toolchain.join("bin").join(executable), b"\x7fELF")
            .expect("create ELF identity fixture");
    }
    let registry = base.join("trusted-registry");
    fs::create_dir_all(&registry).expect("create offline registry");
    (toolchain, registry)
}

fn model_tool(name: &str, arguments: Value) -> String {
    json!({
        "message": {
            "role": "assistant",
            "tool_calls": [{"function": {"name": name, "arguments": arguments}}]
        }
    })
    .to_string()
}

fn model_tools(calls: Vec<(&str, Value)>) -> String {
    json!({
        "message": {
            "role": "assistant",
            "tool_calls": calls
                .into_iter()
                .map(|(name, arguments)| json!({"function": {"name": name, "arguments": arguments}}))
                .collect::<Vec<_>>()
        }
    })
    .to_string()
}

fn model_text(content: &str) -> String {
    json!({"message":{"role":"assistant","content":content}}).to_string()
}

fn mock_server(responses: Vec<String>) -> (SocketAddr, JoinHandle<Vec<Vec<u8>>>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind local model fixture");
    let address = listener.local_addr().expect("read model fixture address");
    let handle = thread::spawn(move || {
        responses
            .into_iter()
            .map(|body| {
                let (mut stream, _) = listener.accept().expect("accept model request");
                let request = read_request(&mut stream);
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .expect("write model fixture response");
                request
            })
            .collect()
    });
    (address, handle)
}

fn read_request(stream: &mut TcpStream) -> Vec<u8> {
    let mut request = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        let count = stream.read(&mut chunk).expect("read model request");
        if count == 0 {
            break;
        }
        request.extend_from_slice(&chunk[..count]);
        let Some(header_end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&request[..header_end]);
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .expect("model request content length");
        if request.len() >= header_end + 4 + content_length {
            break;
        }
    }
    request
}

fn verified_args(workspace: &Path, max_actions: &str, file: &str) -> Vec<OsString> {
    let mut args = vec![
        "--goal",
        "Create the requested output",
        "--max-actions",
        max_actions,
        "--workspace",
    ]
    .into_iter()
    .map(OsString::from)
    .collect::<Vec<_>>();
    args.push(workspace.as_os_str().to_owned());
    args.extend(
        [
            "--model",
            "fixture-model",
            "--verified",
            "--verify-file",
            file,
        ]
        .into_iter()
        .map(OsString::from),
    );
    args
}

fn run(args: &[OsString], input: &str, address: SocketAddr) -> (i32, String, String) {
    let mut input = Cursor::new(input.as_bytes().to_vec());
    let mut output = Vec::new();
    let mut error = Vec::new();
    let code = run_task_with_endpoint(args, &mut input, &mut output, &mut error, address)
        .expect("run verified CLI fixture");
    (
        code,
        String::from_utf8(output).expect("CLI output UTF-8"),
        String::from_utf8(error).expect("CLI error UTF-8"),
    )
}

#[test]
fn repository_context_json_loader_accepts_context_and_rejects_unbounded_input() {
    let fixture = TempWorkspace::new();
    let path = fixture.root.join("context.json");
    let entries = json!([{"name":"slug","declared_in":"src/lib.rs"}]);
    let entry_bytes = serde_json::to_vec(&entries).expect("encode entries").len();
    let valid = json!({"bytes":entry_bytes,"modules":entries});
    fs::write(&path, serde_json::to_vec(&valid).expect("encode context"))
        .expect("write context fixture");
    assert_eq!(
        read_repository_context_json(&path).expect("read context"),
        valid
    );

    fs::write(&path, json!({"bytes":4097,"modules":[]}).to_string())
        .expect("write over-budget context");
    assert!(read_repository_context_json(&path)
        .expect_err("reject over-budget context")
        .to_string()
        .contains("byte count must not exceed"));

    let oversized_entries = json!([{"excerpt":"x".repeat(
        crate::harness::context::MAX_REPOSITORY_CONTEXT_BYTES
    )}]);
    let oversized_context = json!({"bytes":0,"snippets":oversized_entries});
    fs::write(
        &path,
        serde_json::to_vec(&oversized_context).expect("encode oversized entries"),
    )
    .expect("write oversized entries");
    assert!(read_repository_context_json(&path)
        .expect_err("reject entries over the actual byte budget")
        .to_string()
        .contains("entries must not exceed"));

    fs::write(&path, r#"{"bytes":1,"modules":[]}"#).expect("write mismatched byte count");
    assert!(read_repository_context_json(&path)
        .expect_err("reject mismatched byte count")
        .to_string()
        .contains("does not match its entries"));

    fs::write(
        &path,
        vec![b'x'; crate::harness::context::MAX_REPOSITORY_CONTEXT_JSON_BYTES + 1],
    )
    .expect("write oversized context file");
    assert!(read_repository_context_json(&path)
        .expect_err("reject oversized file")
        .to_string()
        .contains("must not exceed"));
}

#[test]
fn repository_context_json_errors_preserve_io_and_redact_invalid_input() {
    use super::RepositoryContextReadError;
    use std::error::Error;

    let fixture = TempWorkspace::new();
    let path = fixture.root.join("context.json");
    let error = read_repository_context_json(&path).unwrap_err();
    assert!(matches!(error, RepositoryContextReadError::Read(_, _)));
    let cause = error.source().unwrap().downcast_ref::<io::Error>().unwrap();
    assert_eq!(cause.kind(), io::ErrorKind::NotFound);

    fs::write(&path, b"private-marker").unwrap();
    let error = read_repository_context_json(&path).unwrap_err();
    assert!(matches!(error, RepositoryContextReadError::InvalidJson));
    assert_eq!(
        error.to_string(),
        "repository context file must contain valid JSON"
    );
    assert!(!format!("{error:?}").contains("private-marker"));
    assert!(error.source().is_none());
}

#[test]
fn repository_context_json_rejects_local_provider_before_network_access() {
    let fixture = TempWorkspace::new();
    let context_path = fixture.root.join("context.json");
    fs::write(&context_path, r#"{"bytes":2,"modules":[]}"#).expect("write context fixture");
    let args = [
        OsString::from("--goal"),
        OsString::from("Read the brief"),
        OsString::from("--max-actions"),
        OsString::from("1"),
        OsString::from("--workspace"),
        fixture.workspace.as_os_str().to_owned(),
        OsString::from("--model"),
        OsString::from("qwen3"),
        OsString::from("--no-config"),
        OsString::from("--repository-context-json"),
        context_path.into_os_string(),
    ];
    let mut input = Cursor::new(Vec::<u8>::new());
    let mut output = Vec::new();
    let mut error = Vec::new();
    let code = run_task_with_endpoint(
        &args,
        &mut input,
        &mut output,
        &mut error,
        SocketAddr::from(([127, 0, 0, 1], 0)),
    )
    .expect("reject unsupported context provider");

    assert_eq!(code, 2);
    assert!(String::from_utf8_lossy(&error)
        .contains("--repository-context-json is supported by OpenAI-compatible providers"));
    assert!(output.is_empty());
}

#[test]
fn task_observation_context_compaction_is_opt_in_and_emits_safe_accounting() {
    let fixture = TempWorkspace::new();
    let large_text = format!(
        "beginning evidence\n{}\nending evidence",
        "older detail\n".repeat(4_000)
    );
    fs::write(fixture.path().join("large.txt"), &large_text).expect("write large fixture");
    let (address, server) = mock_server(vec![
        model_tool("read_file", json!({"path":"large.txt"})),
        model_tool("complete_task", json!({"result":"read complete"})),
    ]);
    let args = vec![
        OsString::from("--goal"),
        OsString::from("Read the large fixture and finish"),
        OsString::from("--max-actions"),
        OsString::from("2"),
        OsString::from("--workspace"),
        fixture.path().as_os_str().to_owned(),
        OsString::from("--model"),
        OsString::from("fixture-model"),
        OsString::from("--no-config"),
        OsString::from("--observation-context-budget-bytes"),
        OsString::from("1024"),
    ];

    let (code, output, error) = run(&args, "", address);

    assert_eq!(code, 0, "{error}\n{output}");
    let requests = server.join().expect("mock model requests complete");
    assert_eq!(requests.len(), 2);
    let second_request = String::from_utf8_lossy(&requests[1]);
    assert!(second_request.contains("large.txt"));
    assert!(second_request.contains("Rejentt context note: text compacted"));
    assert!(second_request.contains("sha256="));
    assert!(error.contains("REJENTT_CONTEXT_COMPACTION"));
    assert!(error.contains("\"original_bytes\":"));
    assert!(error.contains("\"sent_bytes\":"));
    assert!(output.contains("beginning evidence"));
    assert!(output.contains("ending evidence"));
}

#[test]
fn observation_context_budget_argument_rejects_invalid_and_inapplicable_values() {
    let fixture = TempWorkspace::new();
    for value in ["0", "2097153", "not-a-number"] {
        let args = [
            OsString::from("--goal"),
            OsString::from("Read the fixture"),
            OsString::from("--max-actions"),
            OsString::from("1"),
            OsString::from("--observation-context-budget-bytes"),
            OsString::from(value),
        ];
        let mut input = Cursor::new(Vec::<u8>::new());
        let mut output = Vec::new();
        let mut error = Vec::new();
        let code = super::run_task_with_endpoint(
            &args,
            &mut input,
            &mut output,
            &mut error,
            SocketAddr::from(([127, 0, 0, 1], 0)),
        )
        .expect("reject an invalid budget before running a task");
        assert_eq!(code, 2);
        assert!(String::from_utf8_lossy(&error).contains("observation context budget"));
        assert!(output.is_empty());
    }

    let args = [
        OsString::from("--goal"),
        OsString::from("Read the fixture"),
        OsString::from("--max-actions"),
        OsString::from("1"),
        OsString::from("--observation-context-budget-bytes"),
        OsString::from("1024"),
    ];
    let mut input = Cursor::new(Vec::<u8>::new());
    let mut output = Vec::new();
    let mut error = Vec::new();
    let code = super::run_task_with_endpoint(
        &args,
        &mut input,
        &mut output,
        &mut error,
        SocketAddr::from(([127, 0, 0, 1], 0)),
    )
    .expect("reject the option without contacting a model");
    assert_eq!(code, 2);
    assert!(String::from_utf8_lossy(&error).contains("requires a model-backed task"));
    assert!(output.is_empty());
    assert!(fixture.path().is_dir());
}

#[test]
fn verified_cli_passes_task_session_file_evidence_without_correction() {
    let fixture = TempWorkspace::new();
    let (address, server) = mock_server(vec![model_tool(
        "create_file",
        json!({"path":"expected.txt","contents":"verified"}),
    )]);

    let (code, output, error) = run(
        &verified_args(fixture.path(), "2", "expected.txt"),
        "complete artifact ready\n",
        address,
    );
    assert_eq!(code, 0, "{error}");
    assert!(output.contains("Task outcome: succeeded"));
    assert!(output.contains("Verification: Passed"));
    assert!(output.contains("Correction: not needed; checks passed"));
    assert!(output.contains("Actions: 2/2"));
    assert_eq!(
        fs::read(fixture.path().join("expected.txt")).unwrap(),
        b"verified"
    );
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
fn verified_cli_accepts_registered_patch_evidence_for_the_exact_file() {
    let fixture = TempWorkspace::new();
    fs::write(fixture.path().join("expected.txt"), "old\n").expect("write initial file");
    let patch = "--- a/expected.txt\n+++ b/expected.txt\n@@ -1 +1 @@\n-old\n+new\n";
    let (address, server) = mock_server(vec![model_tool(
        "apply_patch",
        json!({"path":"expected.txt", "patch":patch}),
    )]);

    let (code, output, error) = run(
        &verified_args(fixture.path(), "2", "expected.txt"),
        "complete patched file\n",
        address,
    );

    assert_eq!(code, 0, "{error}");
    assert!(output.contains("Verification: Passed"));
    assert_eq!(
        fs::read(fixture.path().join("expected.txt")).unwrap(),
        b"new\n"
    );
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
fn verified_cli_accepts_successful_read_evidence_for_the_exact_file() {
    let fixture = TempWorkspace::new();
    fs::write(fixture.path().join("expected.txt"), "readable").expect("write file");
    let (address, server) = mock_server(vec![model_tool(
        "read_file",
        json!({"path":"expected.txt"}),
    )]);

    let (code, output, error) = run(
        &verified_args(fixture.path(), "2", "expected.txt"),
        "complete read verified\n",
        address,
    );

    assert_eq!(code, 0, "{error}");
    assert!(output.contains("Task outcome: succeeded"));
    assert!(output.contains("Verification: Passed"));
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
fn verified_cli_accepts_successful_range_read_evidence_for_the_exact_file() {
    let fixture = TempWorkspace::new();
    fs::write(fixture.path().join("expected.txt"), "first\nsecond\n").expect("write file");
    let (address, server) = mock_server(vec![model_tool(
        "read_range",
        json!({"path":"expected.txt","start_line":1,"max_lines":2}),
    )]);

    let (code, output, error) = run(
        &verified_args(fixture.path(), "2", "expected.txt"),
        "complete range read verified\n",
        address,
    );

    assert_eq!(code, 0, "{error}");
    assert!(output.contains("Task outcome: succeeded"));
    assert!(output.contains("Verification: Passed"));
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
fn verified_cli_accepts_successful_replace_evidence_for_the_exact_file() {
    let fixture = TempWorkspace::new();
    let path = fixture.path().join("expected.txt");
    fs::write(&path, "old text").expect("write file");
    let (address, server) = mock_server(vec![model_tool(
        "replace_text",
        json!({
            "path":"expected.txt",
            "match_text":"old text",
            "replacement_text":"new text"
        }),
    )]);

    let (code, output, error) = run(
        &verified_args(fixture.path(), "2", "expected.txt"),
        "complete replacement verified\n",
        address,
    );

    assert_eq!(code, 0, "{error}");
    assert!(output.contains("Task outcome: succeeded"));
    assert!(output.contains("Verification: Passed"));
    assert_eq!(fs::read(path).unwrap(), b"new text");
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
fn verified_cli_corrects_unknown_file_evidence_once_within_the_original_budget() {
    let fixture = TempWorkspace::new();
    let (address, server) = mock_server(vec![
        model_tool(
            "create_file",
            json!({"path":"wrong.txt","contents":"not the requested output"}),
        ),
        model_text("The expected output file is missing; create it."),
        model_tool(
            "create_file",
            json!({"path":"expected.txt","contents":"corrected"}),
        ),
    ]);

    let (code, output, error) = run(
        &verified_args(fixture.path(), "7", "expected.txt"),
        "complete initial plan\ncomplete corrected plan\n",
        address,
    );
    assert_eq!(code, 0, "{error}");
    assert!(output.contains("Verification: Passed"));
    assert!(output.contains("Correction: attempted once"));
    assert!(output.contains("Actions: 4/7"));
    assert_eq!(
        fs::read(fixture.path().join("expected.txt")).unwrap(),
        b"corrected"
    );
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 3);
}

#[test]
fn verified_cli_reports_unknown_when_budget_cannot_fit_a_correction() {
    let fixture = TempWorkspace::new();
    let (address, server) = mock_server(vec![model_tool(
        "create_file",
        json!({"path":"wrong.txt","contents":"not the requested output"}),
    )]);

    let (code, output, _error) = run(
        &verified_args(fixture.path(), "2", "expected.txt"),
        "complete initial plan\n",
        address,
    );
    assert_eq!(code, 1);
    assert!(output.contains("Task outcome: failed"));
    assert!(output.contains("Verification: Unknown"));
    assert!(output.contains("Correction: skipped; insufficient remaining action budget"));
    assert!(output.contains("Actions remaining: 0"));
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
fn verified_cli_reports_failed_file_evidence_without_retrying_the_failed_action() {
    let fixture = TempWorkspace::new();
    let (address, server) = mock_server(vec![model_tool(
        "read_file",
        json!({"path":"expected.txt"}),
    )]);

    let (code, output, error) = run(
        &verified_args(fixture.path(), "5", "expected.txt"),
        "",
        address,
    );
    assert_eq!(code, 1);
    assert!(output.contains("Task outcome: failed"));
    assert!(output.contains("Verification: Failed"), "{error}\n{output}");
    assert!(output.contains("Correction: skipped; initial turn did not complete normally"));
    assert!(output.contains("Stop reason: ActionFailed"));
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
fn verified_cli_prefers_failed_file_evidence_over_success_in_the_same_turn() {
    let fixture = TempWorkspace::new();
    let path = fixture.path().join("expected.txt");
    fs::write(&path, "existing").expect("write existing file");
    let proposed = model_tools(vec![
        ("read_file", json!({"path":"expected.txt"})),
        (
            "create_file",
            json!({"path":"expected.txt","contents":"replace is not allowed"}),
        ),
    ]);
    let (address, server) = mock_server(vec![proposed.clone(), proposed]);

    let (code, output, error) = run(
        &verified_args(fixture.path(), "5", "expected.txt"),
        "",
        address,
    );

    assert_eq!(code, 1, "{error}");
    assert!(output.contains("Verification: Failed"), "{error}\n{output}");
    assert!(output.contains("Stop reason: ActionFailed"));
    assert_eq!(fs::read(path).unwrap(), b"existing");
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
fn verified_cli_does_not_treat_directory_creation_failure_as_file_evidence() {
    let fixture = TempWorkspace::new();
    fs::write(fixture.path().join("expected.txt"), "existing").expect("write file");
    let (address, server) = mock_server(vec![model_tool(
        "create_directory",
        json!({"path":"expected.txt"}),
    )]);

    let (code, output, error) = run(
        &verified_args(fixture.path(), "5", "expected.txt"),
        "",
        address,
    );

    assert_eq!(code, 1, "{error}");
    assert!(output.contains("Verification: Unknown"));
    assert!(output.contains("Stop reason: ActionFailed"));
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
fn verified_cli_does_not_treat_successful_directory_creation_as_file_evidence() {
    let fixture = TempWorkspace::new();
    let path = fixture.path().join("expected.txt");
    let (address, server) = mock_server(vec![model_tool(
        "create_directory",
        json!({"path":"expected.txt"}),
    )]);

    let (code, output, error) = run(
        &verified_args(fixture.path(), "2", "expected.txt"),
        "complete directory created\n",
        address,
    );

    assert_eq!(code, 1, "{error}");
    assert!(output.contains("Verification: Unknown"));
    assert!(path.is_dir());
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
fn verified_cli_does_not_retry_denied_workspace_operations() {
    let fixture = TempWorkspace::new();
    let outside = fixture.root.join("outside.txt");
    fs::write(&outside, "unchanged").expect("write outside sentinel");
    let (address, server) = mock_server(vec![model_tool(
        "create_file",
        json!({"path":"../outside.txt","contents":"must be denied"}),
    )]);

    let (code, output, _) = run(
        &verified_args(fixture.path(), "5", "expected.txt"),
        "",
        address,
    );
    assert_eq!(code, 1);
    assert!(output.contains("Verification: Unknown"));
    assert!(output.contains("Correction: skipped; initial turn did not complete normally"));
    assert!(output.contains("Stop reason: ActionFailed"));
    assert_eq!(fs::read(&outside).unwrap(), b"unchanged");
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
fn verified_cli_preserves_cancellation_and_unknown_evidence() {
    let fixture = TempWorkspace::new();
    let (address, server) = mock_server(vec![model_tool(
        "create_file",
        json!({"path":"wrong.txt","contents":"not the requested output"}),
    )]);

    let (code, output, _) = run(
        &verified_args(fixture.path(), "5", "expected.txt"),
        "cancel\n",
        address,
    );
    assert_eq!(code, 130);
    assert!(output.contains("Task outcome: cancelled by caller"));
    assert!(output.contains("Verification: Unknown"));
    assert!(output.contains("Correction: skipped; initial turn did not complete normally"));
    assert!(output.contains("Stop reason: Cancelled"));
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
fn verified_cli_resume_requires_fresh_file_observation_and_repeated_options() {
    let fixture = TempWorkspace::new();
    let checkpoint = fixture.root.join("pause.json");
    let (address, server) = mock_server(vec![
        model_tool(
            "create_file",
            json!({"path":"expected.txt","contents":"saved output"}),
        ),
        model_tool("read_file", json!({"path":"expected.txt"})),
    ]);

    let mut first_args = verified_args(fixture.path(), "3", "expected.txt");
    first_args.extend([
        OsString::from("--checkpoint-out"),
        checkpoint.as_os_str().to_owned(),
    ]);
    let (first_code, first_output, first_error) = run(&first_args, "continue\n", address);
    assert_eq!(first_code, 0, "{first_error}\n{first_output}");
    assert!(first_output.contains("Task outcome: paused (still running)"));
    assert!(first_output.contains("Correction: deferred until checkpoint resume"));

    let mut resume_args = vec![
        "--resume",
        checkpoint.to_str().unwrap(),
        "--max-actions",
        "2",
        "--workspace",
    ]
    .into_iter()
    .map(OsString::from)
    .collect::<Vec<_>>();
    resume_args.push(fixture.path().as_os_str().to_owned());
    resume_args.extend(
        [
            "--model",
            "fixture-model",
            "--verified",
            "--verify-file",
            "expected.txt",
        ]
        .into_iter()
        .map(OsString::from),
    );
    let (resume_code, resume_output, resume_error) =
        run(&resume_args, "complete resumed task\n", address);
    assert_eq!(resume_code, 0, "{resume_error}");
    assert!(resume_output.contains("Task outcome: succeeded"));
    assert!(resume_output.contains("Verification: Passed"));
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
fn verified_cli_resume_rechecks_tests_after_a_later_turn_mutates_the_workspace() {
    let fixture = TempWorkspace::new();
    let checkpoint = fixture.root.join("after-passing-test.json");
    let mut session = TaskSession::new_in_workspace(fixture.path()).unwrap();
    let (task_id, turn_id) = {
        let task = session.create_task("Create the requested output");
        task.transition(TaskState::Running).unwrap();
        let task_id = task.id();
        let turn_id = task.create_turn().unwrap();
        task.transition_turn(turn_id, TurnState::Running).unwrap();
        (task_id, turn_id)
    };
    session
        .complete_turn_with_activity(
            task_id,
            turn_id,
            TurnOutcome::Success {
                result: "continued after tests".to_owned(),
            },
            &[
                TurnActivitySummary::ProcessFinished {
                    succeeded: true,
                    output_bytes: 0,
                },
                TurnActivitySummary::OfflineCargoTestFinished {
                    filter_hash: None,
                    passed: true,
                    retry_any_filter: false,
                },
                TurnActivitySummary::Continued,
            ],
        )
        .unwrap();
    fs::write(&checkpoint, session.export_checkpoint().unwrap()).unwrap();

    let (address, server) = mock_server(vec![model_tool(
        "create_file",
        json!({"path":"expected.txt","contents":"created after tests"}),
    )]);
    let mut args = vec![
        "--resume",
        checkpoint.to_str().unwrap(),
        "--max-actions",
        "2",
        "--workspace",
    ]
    .into_iter()
    .map(OsString::from)
    .collect::<Vec<_>>();
    args.push(fixture.path().as_os_str().to_owned());
    args.extend(
        [
            "--model",
            "fixture-model",
            "--verified",
            "--verify-file",
            "expected.txt",
        ]
        .into_iter()
        .map(OsString::from),
    );

    let (code, output, error) = run(&args, "complete output created\n", address);

    assert_eq!(code, 1, "{error}\n{output}");
    assert!(output.contains("Task outcome: failed"));
    assert!(output.contains("Verification: Passed"));
    assert!(output.contains("Test verification: Failed"));
    assert_eq!(
        fs::read(fixture.path().join("expected.txt")).unwrap(),
        b"created after tests"
    );
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
fn verified_cli_resume_keeps_failed_test_filter_after_unrelated_pass_and_continue() {
    let fixture = TempWorkspace::new();
    let checkpoint = fixture.root.join("after-filter-mismatch.json");
    let mut session = TaskSession::new_in_workspace(fixture.path()).unwrap();
    let (task_id, turn_id) = {
        let task = session.create_task("Create the requested output");
        task.transition(TaskState::Running).unwrap();
        let task_id = task.id();
        let turn_id = task.create_turn().unwrap();
        task.transition_turn(turn_id, TurnState::Running).unwrap();
        (task_id, turn_id)
    };
    session
        .complete_turn_with_activity(
            task_id,
            turn_id,
            TurnOutcome::Success {
                result: "continued after a mismatched test rerun".to_owned(),
            },
            &[
                TurnActivitySummary::ProcessFinished {
                    succeeded: false,
                    output_bytes: 0,
                },
                TurnActivitySummary::OfflineCargoTestFinished {
                    filter_hash: Some([1; 32]),
                    passed: false,
                    retry_any_filter: false,
                },
                TurnActivitySummary::TextReplaced { bytes_written: 18 },
                TurnActivitySummary::ProcessFinished {
                    succeeded: true,
                    output_bytes: 0,
                },
                TurnActivitySummary::OfflineCargoTestFinished {
                    filter_hash: Some([2; 32]),
                    passed: true,
                    retry_any_filter: false,
                },
                TurnActivitySummary::Continued,
            ],
        )
        .unwrap();
    fs::write(&checkpoint, session.export_checkpoint().unwrap()).unwrap();

    let (address, server) = mock_server(vec![model_tool(
        "create_file",
        json!({"path":"expected.txt","contents":"created after mismatch"}),
    )]);
    let mut args = vec![
        "--resume",
        checkpoint.to_str().unwrap(),
        "--max-actions",
        "2",
        "--workspace",
    ]
    .into_iter()
    .map(OsString::from)
    .collect::<Vec<_>>();
    args.push(fixture.path().as_os_str().to_owned());
    args.extend(
        [
            "--model",
            "fixture-model",
            "--verified",
            "--verify-file",
            "expected.txt",
        ]
        .into_iter()
        .map(OsString::from),
    );

    let (code, output, error) = run(&args, "complete output created\n", address);

    assert_eq!(code, 1, "{error}\n{output}");
    assert!(output.contains("Task outcome: failed"));
    assert!(output.contains("Verification: Passed"));
    assert!(output.contains("Test verification: Failed"));
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
fn verified_cli_checkpoint_after_correction_keeps_the_invocation_allowance_used() {
    let fixture = TempWorkspace::new();
    let checkpoint = fixture.root.join("pause-after-correction.json");
    let (address, server) = mock_server(vec![
        model_tool(
            "create_file",
            json!({"path":"wrong.txt","contents":"not the requested output"}),
        ),
        model_text("The required file is missing; create it."),
        model_tool(
            "create_file",
            json!({"path":"expected.txt","contents":"corrected"}),
        ),
        model_tool("read_file", json!({"path":"expected.txt"})),
    ]);

    let mut first_args = verified_args(fixture.path(), "7", "expected.txt");
    first_args.extend([
        OsString::from("--checkpoint-out"),
        checkpoint.as_os_str().to_owned(),
    ]);
    let (first_code, first_output, first_error) =
        run(&first_args, "complete initial turn\ncontinue\n", address);
    assert_eq!(first_code, 0, "{first_error}\n{first_output}");
    assert!(first_output.contains("Task outcome: paused (still running)"));
    assert!(first_output.contains("Correction: attempted once"));
    assert!(first_output.contains("Checkpoint saved:"));
    assert_eq!(
        fs::read(fixture.path().join("expected.txt")).unwrap(),
        b"corrected"
    );

    let mut resume_args = vec![
        "--resume",
        checkpoint.to_str().unwrap(),
        "--max-actions",
        "2",
        "--workspace",
    ]
    .into_iter()
    .map(OsString::from)
    .collect::<Vec<_>>();
    resume_args.push(fixture.path().as_os_str().to_owned());
    resume_args.extend(
        [
            "--model",
            "fixture-model",
            "--verified",
            "--verify-file",
            "expected.txt",
        ]
        .into_iter()
        .map(OsString::from),
    );
    let (resume_code, resume_output, resume_error) =
        run(&resume_args, "complete resumed turn\n", address);
    assert_eq!(resume_code, 0, "{resume_error}");
    assert!(resume_output.contains("Task outcome: succeeded"));
    assert!(resume_output.contains("Verification: Passed"));
    assert_eq!(server.join().unwrap().len(), 4);
}

#[test]
fn verified_json_pause_can_resume_after_observation_delivery_fails() {
    #[derive(Default)]
    struct DisconnectedObservationWriter {
        prior_output: Vec<u8>,
    }

    impl Write for DisconnectedObservationWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.starts_with(b"Observation ")
                && self.prior_output.ends_with(b"continue, or cancel: ")
            {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "verified observation consumer disconnected",
                ));
            }
            self.prior_output.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let fixture = TempWorkspace::new();
    let checkpoint = fixture.root.join("verified-pause.json");
    let path = fixture.path().join("expected.txt");
    let (address, server) = mock_server(vec![model_tool(
        "create_file",
        json!({"path":"expected.txt","contents":"first action"}),
    )]);
    let mut args = verified_args(fixture.path(), "3", "expected.txt");
    args.extend([
        OsString::from("--json"),
        OsString::from("--checkpoint-out"),
        checkpoint.as_os_str().to_owned(),
    ]);

    let mut events = Vec::new();
    let error = run_task_with_endpoint(
        &args,
        &mut Cursor::new(b"continue\n"),
        &mut events,
        &mut DisconnectedObservationWriter::default(),
        address,
    )
    .expect_err("broken human-output sink must still be reported");
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert_eq!(server.join().unwrap().len(), 1);
    assert_eq!(fs::read_to_string(&path).unwrap(), "first action");

    let saved: Value = serde_json::from_slice(&fs::read(&checkpoint).unwrap()).unwrap();
    let task_id = saved["tasks"][0]["id"].as_str().expect("saved task ID");
    let paused_event: Value = serde_json::from_slice(&events).expect("one JSONL event");
    assert_eq!(paused_event["task_id"], task_id);

    // A replay of the first action must not replace the current file.
    fs::write(&path, "changed before resume").unwrap();
    let resume_args = [
        OsString::from("--json"),
        OsString::from("--resume"),
        checkpoint.into_os_string(),
        OsString::from("--workspace"),
        fixture.path().as_os_str().to_owned(),
        OsString::from("--max-actions"),
        OsString::from("3"),
    ];
    let (code, resumed, diagnostics) = run(
        &resume_args,
        "read expected.txt\ncreate next.txt resumed\ncomplete done\n",
        address,
    );
    assert_eq!(code, 0, "{diagnostics}");
    let resumed: Value = serde_json::from_str(&resumed).expect("one resumed JSONL event");
    assert_eq!(resumed["task_id"], task_id);
    assert!(diagnostics.contains("changed before resume"));
    assert_eq!(fs::read_to_string(&path).unwrap(), "changed before resume");
    assert_eq!(
        fs::read_to_string(fixture.path().join("next.txt")).unwrap(),
        "resumed",
    );
}

#[test]
fn verified_cli_rejects_hosted_provider_before_credential_lookup() {
    let fixture = TempWorkspace::new();
    let args = [
        "--goal",
        "Create the requested output",
        "--max-actions",
        "2",
        "--workspace",
        fixture.path().to_str().unwrap(),
        "--model",
        "fixture-model",
        "--provider",
        "cloudflare",
        "--verified",
        "--verify-file",
        "expected.txt",
    ]
    .into_iter()
    .map(OsString::from)
    .collect::<Vec<_>>();
    let (code, output, error) = run(&args, "", SocketAddr::from(([127, 0, 0, 1], 0)));
    assert_eq!(code, 2);
    assert!(output.is_empty());
    assert!(error.contains("--verified requires the local Ollama provider"));
}

#[test]
fn verified_cli_rejects_configured_hosted_provider_before_credential_lookup() {
    let fixture = TempWorkspace::new();
    let config_path = fixture.root.join("model-config.toml");
    fs::write(
        &config_path,
        "model = \"fixture-model\"\nprovider = \"cloudflare\"\n",
    )
    .expect("write configured model defaults");
    let args = [
        "--goal",
        "Create the requested output",
        "--max-actions",
        "2",
        "--workspace",
        fixture.path().to_str().unwrap(),
        "--verified",
        "--verify-file",
        "expected.txt",
    ]
    .into_iter()
    .map(OsString::from)
    .collect::<Vec<_>>();
    let mut input = Cursor::new(Vec::new());
    let mut output = Vec::new();
    let mut error = Vec::new();
    let code = run_task_with_selection_loader(
        &args,
        &mut input,
        &mut output,
        &mut error,
        SocketAddr::from(([127, 0, 0, 1], 0)),
        true,
        |stderr| {
            let Some(defaults) = super::super::config::load_model_defaults(&config_path)
                .map_err(super::super::model_selection::ConfiguredModelSelectionError::Config)?
            else {
                return Ok(None);
            };
            writeln!(
                stderr,
                "using model defaults from {}",
                defaults.path.display()
            )
            .expect("write fixture diagnostic");
            Ok(Some(defaults))
        },
    )
    .expect("run configured provider preflight fixture");

    let error = String::from_utf8(error).unwrap();
    assert_eq!(code, 2);
    assert!(output.is_empty());
    assert!(error.contains("--verified requires the local Ollama provider"));
    assert!(!error.contains("CLOUDFLARE_ACCOUNT_ID"));
}

#[test]
fn task_without_verified_mode_keeps_the_existing_caller_directed_flow() {
    let fixture = TempWorkspace::new();
    let mut args = vec![
        "--goal",
        "Create one output file",
        "--max-actions",
        "2",
        "--workspace",
    ]
    .into_iter()
    .map(OsString::from)
    .collect::<Vec<_>>();
    args.push(fixture.path().as_os_str().to_owned());

    let (code, output, error) = run(
        &args,
        "create output.txt original behavior\ncomplete output created\n",
        SocketAddr::from(([127, 0, 0, 1], 0)),
    );

    assert_eq!(code, 0, "{error}");
    assert!(output.contains("Task outcome: succeeded"));
    assert!(output.contains("Actions: 2/2"));
    let report_sections = [
        "Task state:",
        "Task outcome:",
        "Turn state:",
        "Turn outcome:",
        "Actions: 2/2",
        "Task lifecycle history (metadata only):",
        "Turn lifecycle history (metadata only):",
        "Activity history (metadata only):",
    ];
    let positions = report_sections.map(|section| {
        output
            .find(section)
            .unwrap_or_else(|| panic!("missing {section} in {output}"))
    });
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(!output.contains("Verification:"));
    assert_eq!(
        fs::read(fixture.path().join("output.txt")).unwrap(),
        b"original behavior"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn offline_profile_ignores_project_config_and_fails_before_model_selection() {
    let _environment_lock = lock_environment();
    let fixture = TempWorkspace::new();
    let user_config_home = fixture.root.join("user-config");
    fs::create_dir_all(&user_config_home).expect("create separate user config home");
    let _restore_config_home =
        RestoreEnvironmentVariable::set("XDG_CONFIG_HOME", &user_config_home);
    let project_config = fixture.root.join("project-settings.toml");
    fs::write(
        &project_config,
        "model = \"fixture-model\"\nprovider = \"ollama\"\n",
    )
    .expect("write hostile project model config");
    let (toolchain, registry) = create_offline_profile_roots(&fixture.root);
    let project_profile = project_config.with_file_name("offline-process.json");
    fs::write(
        &project_profile,
        serde_json::to_vec(&json!({
            "version": 1,
            "toolchain_root": toolchain,
            "registry_root": registry,
        }))
        .unwrap(),
    )
    .expect("write project-side process settings");
    fs::write(
        fixture.path().join("offline-process.json"),
        fs::read(&project_profile).unwrap(),
    )
    .expect("write workspace process settings");
    let _restore_project_config =
        RestoreEnvironmentVariable::set("REJENTT_CONFIG", project_config.as_os_str());

    let mut arguments = vec![
        "--goal",
        "Check that the host profile stays private",
        "--max-actions",
        "1",
        "--workspace",
    ]
    .into_iter()
    .map(OsString::from)
    .collect::<Vec<_>>();
    arguments.push(fixture.path().as_os_str().to_owned());
    arguments.extend(
        ["--sandbox-profile", "offline"]
            .into_iter()
            .map(OsString::from),
    );
    let selection_calls = std::cell::Cell::new(0);
    let mut input = Cursor::new(Vec::<u8>::new());
    let mut output = Vec::new();
    let mut error = Vec::new();
    let code = run_task_with_selection_loader(
        &arguments,
        &mut input,
        &mut output,
        &mut error,
        SocketAddr::from(([127, 0, 0, 1], 0)),
        true,
        |_| {
            selection_calls.set(selection_calls.get() + 1);
            Err(super::super::model_selection::ConfiguredModelSelectionError::ProfileFromOverride)
        },
    )
    .expect("missing host profile should be a CLI usage error");

    assert_eq!(code, 2);
    assert!(String::from_utf8(error)
        .unwrap()
        .contains("the offline sandbox profile is not configured"));
    assert!(output.is_empty());
    assert_eq!(selection_calls.get(), 0);
}

#[cfg(target_os = "linux")]
#[test]
fn offline_profile_rejects_a_workspace_that_contains_its_private_settings_file() {
    let _environment_lock = lock_environment();
    let fixture = TempWorkspace::new();
    let _restore_home = RestoreEnvironmentVariable::set("HOME", fixture.path());
    let _restore_config_home = RestoreEnvironmentVariable::remove("XDG_CONFIG_HOME");
    let _restore_project_config = RestoreEnvironmentVariable::remove("REJENTT_CONFIG");
    let (toolchain, registry) = create_offline_profile_roots(&fixture.root);
    let settings_path = fixture.path().join(".config/rejentt/offline-process.json");
    super::super::settings::save_offline_process_configuration(
        &settings_path,
        &toolchain,
        &registry,
    )
    .expect("write private offline process settings into workspace");

    let mut arguments = vec![
        "--goal",
        "Reject a workspace that can edit trusted settings",
        "--max-actions",
        "1",
        "--workspace",
    ]
    .into_iter()
    .map(OsString::from)
    .collect::<Vec<_>>();
    arguments.push(fixture.path().as_os_str().to_owned());
    arguments.extend(
        ["--sandbox-profile", "offline"]
            .into_iter()
            .map(OsString::from),
    );
    let selection_calls = std::cell::Cell::new(0);
    let mut input = Cursor::new(Vec::<u8>::new());
    let mut output = Vec::new();
    let mut error = Vec::new();
    let code = run_task_with_selection_loader(
        &arguments,
        &mut input,
        &mut output,
        &mut error,
        SocketAddr::from(([127, 0, 0, 1], 0)),
        true,
        |_| {
            selection_calls.set(selection_calls.get() + 1);
            Err(super::super::model_selection::ConfiguredModelSelectionError::ProfileFromOverride)
        },
    )
    .expect("overlapping settings file should be a CLI usage error");

    assert_eq!(code, 2);
    assert!(String::from_utf8(error)
        .unwrap()
        .contains("offline process settings must be outside the task workspace"));
    assert!(output.is_empty());
    assert_eq!(selection_calls.get(), 0);
}

#[cfg(target_os = "linux")]
#[test]
fn offline_profile_allows_a_project_under_home_when_user_settings_are_outside_it() {
    let _environment_lock = lock_environment();
    let fixture = TempWorkspace::new();
    let _restore_home = RestoreEnvironmentVariable::set("HOME", &fixture.root);
    let _restore_config_home = RestoreEnvironmentVariable::remove("XDG_CONFIG_HOME");
    let _restore_project_config = RestoreEnvironmentVariable::remove("REJENTT_CONFIG");
    let (toolchain, registry) = create_offline_profile_roots(&fixture.root);
    let settings_path = fixture.root.join(".config/rejentt/offline-process.json");
    super::super::settings::save_offline_process_configuration(
        &settings_path,
        &toolchain,
        &registry,
    )
    .expect("write private user settings outside the project");

    let mut arguments = vec![
        "--goal",
        "Complete a nested project task",
        "--max-actions",
        "1",
        "--workspace",
    ]
    .into_iter()
    .map(OsString::from)
    .collect::<Vec<_>>();
    arguments.push(fixture.path().as_os_str().to_owned());
    arguments.extend(
        ["--sandbox-profile", "offline"]
            .into_iter()
            .map(OsString::from),
    );
    let mut input = Cursor::new(b"complete task safely\n".to_vec());
    let mut output = Vec::new();
    let mut error = Vec::new();
    let code = run_task_with_selection_loader(
        &arguments,
        &mut input,
        &mut output,
        &mut error,
        SocketAddr::from(([127, 0, 0, 1], 0)),
        false,
        |_| panic!("caller-directed task must not select a model"),
    )
    .expect("nested project should not overlap user settings");

    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&error));
    assert!(String::from_utf8(output)
        .unwrap()
        .contains("Task outcome: succeeded"));
}

#[test]
fn verified_cli_skips_correction_when_only_two_action_slots_remain() {
    let fixture = TempWorkspace::new();
    let (address, server) = mock_server(vec![model_tool(
        "create_file",
        json!({"path":"wrong.txt", "contents":"not the requested output"}),
    )]);

    let (code, output, error) = run(
        &verified_args(fixture.path(), "4", "expected.txt"),
        "complete initial plan\n",
        address,
    );

    assert_eq!(code, 1, "{error}");
    assert!(output.contains("Verification: Unknown"));
    assert!(output.contains("Correction: skipped; insufficient remaining action budget"));
    assert!(output.contains("Actions: 2/4"));
    assert!(output.contains("Actions remaining: 2"));
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
fn task_help_documents_verified_mode_and_file_checks() {
    let (code, output, error) = run(
        &[OsString::from("--help")],
        "",
        SocketAddr::from(([127, 0, 0, 1], 0)),
    );
    assert_eq!(code, 0, "{error}");
    assert!(output.contains("--verified"));
    assert!(output.contains("--verify-file PATH"));
    assert!(output.contains("--stream-events-jsonl"));
    assert!(output.contains("enter complete, continue, or cancel"));
    assert!(output.contains("AGENTS.md guidance"));
}

#[test]
fn task_help_documents_stream_text_jsonl_limits() {
    let (code, output, error) = run(
        &[OsString::from("--help")],
        "",
        SocketAddr::from(([127, 0, 0, 1], 0)),
    );

    assert_eq!(code, 0, "{error}");
    assert!(output.contains("--stream-text-jsonl"));
    assert!(output.contains("requires --json"));
    assert!(output.contains("built-in Responses or"));
    assert!(output.contains("Anthropic Messages only; configured profiles and other providers"));
    assert!(output.contains("reject before a provider request"));
    assert!(output.contains("excludes tool arguments"));
    assert!(output.contains("thinking/signatures, prompts and results"));
    assert!(output.contains("partial preview"));
    assert!(output.contains("not saved or replayable"));
}

#[test]
fn task_rejects_unsupported_text_stream_provider_before_local_request() {
    use std::io::ErrorKind;
    use std::time::{Duration, Instant};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake Ollama endpoint");
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    let endpoint = listener.local_addr().expect("listener address");
    let request_observed = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_millis(300);
        loop {
            match listener.accept() {
                Ok((_stream, _)) => return true,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return false;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("accept fake provider request: {error}"),
            }
        }
    });
    let args = [
        "--goal",
        "Create the requested output",
        "--max-actions",
        "1",
        "--model",
        "fixture-model",
        "--json",
        "--stream-text-jsonl",
    ]
    .map(OsString::from);
    let mut input = Cursor::new(Vec::<u8>::new());
    let mut output = Vec::new();
    let mut error = Vec::new();

    let code = run_task_with_endpoint(&args, &mut input, &mut output, &mut error, endpoint)
        .expect("usage error is reported normally");

    assert_eq!(code, 2);
    assert!(String::from_utf8_lossy(&error)
        .contains("selected provider does not support --stream-text-jsonl"));
    assert!(!request_observed.join().expect("request probe completed"));
}

#[cfg(target_os = "linux")]
#[test]
fn task_rejects_text_stream_with_automatic_fallback_before_provider_request() {
    const CHILD_MARKER: &str = "REJENTT_TEST_AUTOMATIC_FALLBACK_STREAM_CHILD";
    if std::env::var_os(CHILD_MARKER).is_some() {
        run_automatic_fallback_stream_fixture();
        return;
    }

    let output = std::process::Command::new(
        std::env::current_exe().expect("resolve the current Rust test executable"),
    )
    .args([
        "--exact",
        "cli::task::tests::task_rejects_text_stream_with_automatic_fallback_before_provider_request",
        "--nocapture",
        "--test-threads=1",
    ])
    .env(CHILD_MARKER, "1")
    .output()
    .expect("run the environment-sensitive fixture in an isolated test process");
    assert!(
        output.status.success(),
        "isolated fixture failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(target_os = "linux")]
fn run_automatic_fallback_stream_fixture() {
    use crate::brain::capability_evidence::{
        now_unix_secs, EvidenceHealth, ProviderEvidenceObservation, ProviderEvidenceRecord,
    };
    use crate::routing::{CapabilityName, CapabilityProvenance};
    use std::time::{Duration, Instant};

    let _environment = lock_environment();
    let settings = crate::test_support::TempDir::with_prefix("rejentt-auto-fallback-stream-");
    let xdg_config_home = settings.path().join("config");
    let _restore_xdg_config = RestoreEnvironmentVariable::set("XDG_CONFIG_HOME", &xdg_config_home);
    let _restore_project_config = RestoreEnvironmentVariable::remove("REJENTT_CONFIG");
    let _restore_api_key =
        RestoreEnvironmentVariable::set("OPENAI_API_KEY", "fixture-token-not-sent");

    let proxy = TcpListener::bind(("127.0.0.1", 0)).expect("bind provider proxy probe");
    proxy
        .set_nonblocking(true)
        .expect("make provider proxy probe nonblocking");
    let proxy_address = proxy.local_addr().expect("read provider proxy address");
    let proxy_url = format!("http://{proxy_address}");
    let _restore_http_proxy = RestoreEnvironmentVariable::set("HTTP_PROXY", &proxy_url);
    let _restore_http_proxy_lower = RestoreEnvironmentVariable::set("http_proxy", &proxy_url);
    let _restore_https_proxy = RestoreEnvironmentVariable::set("HTTPS_PROXY", &proxy_url);
    let _restore_https_proxy_lower = RestoreEnvironmentVariable::set("https_proxy", &proxy_url);
    let _restore_all_proxy = RestoreEnvironmentVariable::set("ALL_PROXY", &proxy_url);
    let _restore_all_proxy_lower = RestoreEnvironmentVariable::set("all_proxy", &proxy_url);
    let _restore_no_proxy = RestoreEnvironmentVariable::set("NO_PROXY", "127.0.0.1,localhost,::1");
    let _restore_no_proxy_lower =
        RestoreEnvironmentVariable::set("no_proxy", "127.0.0.1,localhost,::1");

    let proxy_request = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_millis(300);
        loop {
            match proxy.accept() {
                Ok((mut stream, _)) => {
                    let mut request = [0; 1024];
                    let count = stream.read(&mut request).unwrap_or(0);
                    let _ = stream.write_all(
                        b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    return Some(String::from_utf8_lossy(&request[..count]).into_owned());
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return None;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("accept provider proxy request: {error}"),
            }
        }
    });

    let paths =
        super::super::settings::user_settings_paths().expect("temporary per-user settings path");
    let model = "gpt-4.1";
    let catalog_payload = br#"{
        "openai": {
            "name": "OpenAI",
            "doc": "https://platform.openai.com/docs",
            "models": {
                "gpt-4.1": {
                    "name": "GPT-4.1",
                    "tool_call": true,
                    "limit": {"context": 1047576, "output": 32768},
                    "cost": {"input": 2, "output": 8}
                }
            }
        }
    }"#;
    crate::catalog_sources::import_catalog_payload(
        &super::super::model_catalog::cache_path_for_user_settings(&paths.model),
        &crate::catalog_sources::ModelsDevSource,
        catalog_payload,
        now_unix_secs(),
    )
    .expect("persist temporary catalog pricing for automatic fallback");
    let provider = crate::brain::provider_descriptor_by_selector("openai")
        .copied()
        .expect("OpenAI provider descriptor");
    let credentials = super::super::settings::CredentialStore::empty();
    let (revision, configured) = super::super::setup_probe::configuration_revision_for_provider(
        &paths,
        provider,
        model,
        &credentials,
    )
    .expect("create the temporary provider configuration revision");
    assert!(configured);
    let mut evidence = ProviderEvidenceRecord::new(
        "openai",
        model,
        &revision,
        ProviderEvidenceObservation {
            observed_at_unix_secs: now_unix_secs(),
            health: EvidenceHealth::Healthy,
            latency_ms: 12,
            rate_limit_status: None,
            retry_after_secs: None,
            failure_code: None,
            usage: None,
        },
    )
    .expect("valid successful probe evidence");
    evidence
        .add_capability_fact(
            CapabilityName::DecisionRequest,
            Some(true),
            CapabilityProvenance::Verified,
        )
        .expect("record a verified decision request");
    super::super::model_evidence::record_probe(&paths.model_evidence, evidence)
        .expect("persist temporary successful probe evidence");

    let workspace = TempWorkspace::new();
    let arguments = [
        OsString::from("--goal"),
        OsString::from("Create the requested output"),
        OsString::from("--max-actions"),
        OsString::from("1"),
        OsString::from("--workspace"),
        workspace.path().as_os_str().to_owned(),
        OsString::from("--json"),
        OsString::from("--stream-text-jsonl"),
    ];
    let mut defaults = Some(super::super::config::ModelDefaults {
        model: model.to_owned(),
        provider: Some("openai".to_owned()),
        routing_mode: super::super::config::RoutingMode::Automatic,
        allow_cross_provider_data_transfer: false,
        fallback_budget_micro_usd: Some(1_000_000_000),
        path: paths.model,
    });
    let mut input = Cursor::new(Vec::<u8>::new());
    let mut output = Vec::new();
    let mut error = Vec::new();

    let code = run_task_with_selection_loader(
        &arguments,
        &mut input,
        &mut output,
        &mut error,
        SocketAddr::from(([127, 0, 0, 1], 0)),
        true,
        |_| Ok(defaults.take()),
    )
    .expect("automatic fallback is rejected as a usage error");

    let proxy_request = proxy_request.join().expect("proxy probe completed");
    assert_eq!(code, 2);
    assert!(output.is_empty());
    let error = String::from_utf8_lossy(&error);
    assert!(
        error.contains("--stream-text-jsonl is not supported with automatic fallback"),
        "{error}"
    );
    assert_eq!(proxy_request, None);
}

#[test]
fn task_text_stream_preflight_rejects_verified_and_automatic_fallback_modes() {
    assert_eq!(
        super::stream_text_preflight_error(true, true, false, Some(true)),
        Some("--stream-text-jsonl is not supported with --verified")
    );
    assert_eq!(
        super::stream_text_preflight_error(true, false, true, Some(true)),
        Some("--stream-text-jsonl is not supported with automatic fallback")
    );
}

#[test]
fn verified_cli_rejects_workspace_escape_and_duplicate_check_paths() {
    let fixture = TempWorkspace::new();
    for (files, expected) in [
        (vec!["../outside.txt"], "must not escape the task workspace"),
        (
            vec!["expected.txt", "./expected.txt"],
            "each --verify-file path may be provided only once",
        ),
    ] {
        let mut args = verified_args(fixture.path(), "2", files[0]);
        if files.len() == 2 {
            args.extend(["--verify-file", files[1]].into_iter().map(OsString::from));
        }
        let (code, _, error) = run(&args, "", SocketAddr::from(([127, 0, 0, 1], 0)));
        assert_eq!(code, 2);
        assert!(error.contains(expected), "{error}");
    }

    let long_path = "a".repeat(193);
    for (path, expected) in [
        ("", "must not be empty"),
        ("bad\0path", "must not contain control characters"),
        ("/absolute/path", "must be relative to the task workspace"),
        (long_path.as_str(), "must not exceed 192 UTF-8 bytes"),
    ] {
        let args = verified_args(fixture.path(), "2", path);
        let (code, _, error) = run(&args, "", SocketAddr::from(([127, 0, 0, 1], 0)));
        assert_eq!(code, 2);
        assert!(error.contains(expected), "{error}");
    }

    let mut too_many_paths = verified_args(fixture.path(), "40", "file-0.txt");
    for index in 1..33 {
        too_many_paths.push(OsString::from("--verify-file"));
        too_many_paths.push(OsString::from(format!("file-{index}.txt")));
    }
    let (code, _, error) = run(&too_many_paths, "", SocketAddr::from(([127, 0, 0, 1], 0)));
    assert_eq!(code, 2);
    assert!(error.contains("at most 32 --verify-file paths may be provided"));
}

#[cfg(unix)]
#[test]
fn verified_cli_rejects_non_utf8_verification_paths_before_model_request() {
    use std::os::unix::ffi::OsStringExt;

    let fixture = TempWorkspace::new();
    let mut args = verified_args(fixture.path(), "2", "placeholder.txt");
    args.pop();
    args.push(OsString::from_vec(vec![b'f', b'i', b'l', b'e', 0xff]));

    let (code, _, error) = run(&args, "", SocketAddr::from(([127, 0, 0, 1], 0)));
    assert_eq!(code, 2);
    assert!(error.contains("verification file paths must be valid UTF-8"));
}

#[test]
fn task_requires_action_limit_before_loading_saved_selection() {
    let args = [
        "--permission-mode",
        "ask",
        "--goal",
        "Create the requested output",
        "--verified",
        "--verify-file",
        "expected.txt",
    ]
    .map(OsString::from);
    let selection_loads = Cell::new(0);
    let mut input = Cursor::new(Vec::<u8>::new());
    let mut output = Vec::new();
    let mut error = Vec::new();

    let code = run_task_with_selection_loader(
        &args,
        &mut input,
        &mut output,
        &mut error,
        SocketAddr::from(([127, 0, 0, 1], 0)),
        true,
        |_| {
            selection_loads.set(selection_loads.get() + 1);
            Ok(None)
        },
    )
    .expect("report the missing action limit");

    assert_eq!(code, 2);
    assert!(output.is_empty());
    assert!(String::from_utf8(error)
        .unwrap()
        .contains("the following argument is required: --max-actions"));
    assert_eq!(selection_loads.get(), 0);
}

#[test]
fn task_parser_keeps_help_precedence_and_usage_diagnostics() {
    let endpoint = SocketAddr::from(([127, 0, 0, 1], 0));
    let args = ["--unsupported", "--help"].map(OsString::from);
    let (code, output, error) = run(&args, "", endpoint);
    assert_eq!(code, 0);
    assert!(output.contains("--max-actions"));
    assert!(error.is_empty());

    for (argument, message) in [
        ("--goal", "the following argument is required: --goal"),
        ("--unsupported", "unrecognized arguments: --unsupported"),
    ] {
        let (code, output, error) = run(&[OsString::from(argument)], "", endpoint);
        assert_eq!(code, 2);
        assert!(output.is_empty());
        assert!(error.starts_with("usage: rejentt task "));
        assert!(error.ends_with(&format!("rejentt task: error: {message}\n")));
    }
}

#[test]
fn task_history_stream_disconnect_preserves_accepted_pause_checkpoint() {
    struct RejectHistory<'a> {
        checkpoint: &'a Path,
        delivered: Vec<u8>,
        rejected: bool,
    }

    impl Write for RejectHistory<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let event: Value = serde_json::from_slice(bytes).expect("one JSONL record");
            if event["type"] == "task_lifecycle_changed" {
                assert!(
                    self.checkpoint.is_file(),
                    "save accepted pause before history output"
                );
                self.rejected = true;
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "history consumer disconnected",
                ));
            }
            self.delivered.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let fixture = TempWorkspace::new();
    let checkpoint = fixture.root.join("history-pause.json");
    let endpoint = SocketAddr::from(([127, 0, 0, 1], 0));
    let args = [
        OsString::from("--json"),
        OsString::from("--task-history-events"),
        OsString::from("--task-outcome-events"),
        OsString::from("--no-config"),
        OsString::from("--goal"),
        OsString::from("checkpoint after activity"),
        OsString::from("--max-actions"),
        OsString::from("3"),
        OsString::from("--workspace"),
        fixture.path().as_os_str().to_owned(),
        OsString::from("--checkpoint-out"),
        checkpoint.as_os_str().to_owned(),
    ];
    let mut writer = RejectHistory {
        checkpoint: &checkpoint,
        delivered: Vec::new(),
        rejected: false,
    };
    let error = run_task_with_endpoint(
        &args,
        &mut Cursor::new(b"create first.txt original\ncontinue\n"),
        &mut writer,
        &mut Vec::new(),
        endpoint,
    )
    .expect_err("history sink rejection reaches the caller");
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert!(writer.rejected);
    let delivered: Value = serde_json::from_slice(&writer.delivered).unwrap();
    assert_eq!(delivered["type"], "activity_position_updated");

    let saved: Value = serde_json::from_slice(&fs::read(&checkpoint).unwrap()).unwrap();
    let id = saved["tasks"][0]["id"].as_str().expect("saved task ID");
    let first = fixture.path().join("first.txt");
    assert_eq!(fs::read_to_string(&first).unwrap(), "original");
    fs::write(&first, "modified before resume").unwrap();
    let resume_args = [
        OsString::from("--json"),
        OsString::from("--task-history-events"),
        OsString::from("--task-outcome-events"),
        OsString::from("--no-config"),
        OsString::from("--resume"),
        checkpoint.as_os_str().to_owned(),
        OsString::from("--workspace"),
        fixture.path().as_os_str().to_owned(),
        OsString::from("--max-actions"),
        OsString::from("3"),
    ];
    let (code, resumed, diagnostics) = run(
        &resume_args,
        "create second.txt resumed\ncomplete done\n",
        endpoint,
    );
    assert_eq!(code, 0, "{diagnostics}");
    let outcome: Value = serde_json::from_str(resumed.lines().last().unwrap()).unwrap();
    assert_eq!(outcome["type"], "task_outcome");
    assert_eq!(outcome["task_id"], id);
    assert_eq!(outcome["outcome"], "succeeded");
    assert_eq!(
        fs::read_to_string(&first).unwrap(),
        "modified before resume"
    );
    assert_eq!(
        fs::read_to_string(fixture.path().join("second.txt")).unwrap(),
        "resumed"
    );
}

#[test]
fn task_parser_accepts_stream_text_jsonl_with_json() {
    let args = ["--json", "--stream-text-jsonl"].map(OsString::from);

    let parsed = super::options::parse_task_arguments(&args);

    assert!(parsed.is_ok());
    let parsed = parsed.unwrap();
    assert!(parsed.json);
    assert!(parsed.stream_text_jsonl);
}

#[test]
fn task_parser_keeps_text_streaming_and_saved_history_cursor_options_independent() {
    let args = [
        "--json",
        "--stream-text-jsonl",
        "--task-history-events",
        "--task-history-after",
        "cursor",
        "--resume",
        "checkpoint.json",
    ]
    .map(OsString::from);
    let parsed = super::options::parse_task_arguments(&args).unwrap();
    assert!(parsed.json && parsed.stream_text_jsonl && parsed.task_history_events);
    assert_eq!(parsed.task_history_after.as_deref(), Some("cursor"));
}

#[test]
fn task_parser_rejects_stream_text_jsonl_without_json() {
    let args = ["--stream-text-jsonl"].map(OsString::from);

    let error = super::options::parse_task_arguments(&args)
        .err()
        .expect("text streaming needs JSON output");

    assert_eq!(error, "--stream-text-jsonl requires --json");
}

#[test]
fn task_parser_rejects_duplicate_stream_text_jsonl() {
    let args = ["--json", "--stream-text-jsonl", "--stream-text-jsonl"].map(OsString::from);

    let error = super::options::parse_task_arguments(&args)
        .err()
        .expect("text streaming option must be unique");

    assert_eq!(error, "--stream-text-jsonl may be provided only once");
}

#[test]
fn task_session_setup_reports_a_missing_checkpoint_as_usage_error() {
    let fixture = TempWorkspace::new();
    let path = fixture.path().join("missing.checkpoint");
    let args = [
        OsString::from("--resume"),
        path.as_os_str().to_owned(),
        OsString::from("--max-actions"),
        OsString::from("1"),
        OsString::from("--workspace"),
        fixture.path().as_os_str().to_owned(),
        OsString::from("--no-config"),
    ];
    let (code, output, error) = run(&args, "", SocketAddr::from(([127, 0, 0, 1], 0)));
    assert_eq!(code, 2, "{error}");
    assert!(output.is_empty());
    assert!(error.contains(&format!(
        "rejentt task: error: cannot read checkpoint '{}': ",
        path.display()
    )));
}

#[test]
fn task_completion_does_not_save_a_continue_checkpoint() {
    let fixture = TempWorkspace::new();
    let checkpoint = fixture.root.join("unused.checkpoint");
    let args = [
        OsString::from("--goal"),
        OsString::from("Complete the task"),
        OsString::from("--max-actions"),
        OsString::from("1"),
        OsString::from("--workspace"),
        fixture.path().as_os_str().to_owned(),
        OsString::from("--checkpoint-out"),
        checkpoint.as_os_str().to_owned(),
        OsString::from("--no-config"),
    ];
    let (code, output, error) = run(
        &args,
        "complete finished\n",
        SocketAddr::from(([127, 0, 0, 1], 0)),
    );
    assert_eq!(code, 0, "{error}");
    assert!(output.contains("Task outcome: succeeded"));
    assert!(!output.contains("Checkpoint saved:"));
    assert!(!checkpoint.exists());
}

#[test]
fn task_turn_output_failure_stops_before_checkpoint_and_report() {
    struct RejectObservations(Vec<u8>);

    impl Write for RejectObservations {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.starts_with(b"Observation ") {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "observation sink closed",
                ));
            }
            self.0.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let fixture = TempWorkspace::new();
    let checkpoint = fixture.root.join("unused.checkpoint");
    let args = [
        OsString::from("--goal"),
        OsString::from("Create one output file"),
        OsString::from("--max-actions"),
        OsString::from("3"),
        OsString::from("--workspace"),
        fixture.path().as_os_str().to_owned(),
        OsString::from("--checkpoint-out"),
        checkpoint.as_os_str().to_owned(),
        OsString::from("--no-config"),
    ];
    let mut input = Cursor::new(b"create output.txt kept effect\ncontinue\n");
    let mut output = RejectObservations(Vec::new());
    let mut diagnostics = Vec::new();
    let failure = run_task_with_endpoint(
        &args,
        &mut input,
        &mut output,
        &mut diagnostics,
        SocketAddr::from(([127, 0, 0, 1], 0)),
    )
    .expect_err("the observation error reaches the caller");

    assert_eq!(failure.kind(), io::ErrorKind::BrokenPipe);
    assert_eq!(failure.to_string(), "observation sink closed");
    assert_eq!(
        fs::read(fixture.path().join("output.txt")).expect("completed action remains"),
        b"kept effect"
    );
    assert!(!checkpoint.exists());
    assert!(!String::from_utf8_lossy(&output.0).contains("Task outcome:"));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn pinned_frontend_model_task_keeps_goal_data_and_cancellation_scoped() {
    use crate::streaming::{JsonlEventReader, StreamEvent, TaskInvocationOutcome};
    use crate::task_lifecycle::TaskActivityKind;
    use std::num::NonZeroUsize;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    const FILE: &str = "private-fixture-path.txt";
    const CONTENT: &str = "private-fixture-file-data";
    const GOAL: &str = "frontend fixture prompt\n/help is text, not a command";
    const ABORTED_GOAL: &str = "do not dispatch this cancelled fixture";
    const DENIED_FILE: &str = "nested/fixture-must-not-be-created.txt";
    const ROOT_GUIDANCE: &str = "root guidance fixture marker";
    const NESTED_GUIDANCE: &str = "nested guidance fixture marker";
    const DENIED_GOAL: &str = "--help";
    const STDIN: &str = "unused-direct-turn-input";

    let fixture = TempWorkspace::new();
    let file = fixture.path().join(FILE);
    fs::write(&file, CONTENT).unwrap();
    fs::write(fixture.path().join("AGENTS.md"), ROOT_GUIDANCE).unwrap();
    fs::create_dir(fixture.path().join("nested")).unwrap();
    fs::write(fixture.path().join("nested/AGENTS.md"), NESTED_GUIDANCE).unwrap();
    let root = Arc::new(crate::tools::capture_workspace_root_at(fixture.path()).unwrap());
    let response = |name, arguments| {
        let mut response: Value = serde_json::from_str(&model_tool(name, arguments)).unwrap();
        response["done"] = json!(true);
        format!("{response}\n")
    };
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        use std::time::{Duration, Instant};
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut requests = Vec::new();
        for body in [
            response("read_file", json!({"path": FILE})),
            response("complete_task", json!({"result": "fixture complete"})),
            response(
                "create_file",
                json!({"path": DENIED_FILE, "contents":"fixture write"}),
            ),
        ] {
            let mut stream = loop {
                assert!(
                    Instant::now() < deadline,
                    "no fixture request before deadline"
                );
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("accept fixture request: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(4)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(4)))
                .unwrap();
            requests.push(read_request(&mut stream));
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        assert!(
            matches!(listener.accept(), Err(ref error) if error.kind() == io::ErrorKind::WouldBlock)
        );
        requests
    });

    let run = |goal: &str, expected: TaskInvocationOutcome| {
        let cancelled = expected == TaskInvocationOutcome::Cancelled;
        let binding = Cell::new(None::<Arc<AtomicBool>>);
        let args: Vec<OsString> = [
            "--no-config",
            "--permission-mode",
            "ask",
            "--provider",
            "ollama",
            "--model",
            "fixture-model",
            "--goal",
            goal,
            "--max-actions",
            "2",
            "--json",
            "--task-start-event",
            "--task-history-events",
            "--task-outcome-events",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        let bind = |flag: Arc<AtomicBool>| {
            assert!(binding.take().is_none(), "one bind per invocation");
            flag.store(cancelled, Ordering::SeqCst);
            binding.set(Some(flag));
            Ok(())
        };
        let mut output = Vec::new();
        let mut error = Vec::new();
        let mut input = Cursor::new(STDIN.as_bytes());
        let result = super::run_task_impl(
            &args,
            &mut input,
            &mut output,
            &mut error,
            endpoint,
            super::TaskHost {
                use_config: false,
                workspace_reads_only: true,
                pinned_session: Some(TaskSession::with_workspace_root(Arc::clone(&root))),
                bind_cancellation: Some(&bind),
            },
            |_| panic!("explicit pinned fixture must not load saved routing settings"),
        );
        assert_eq!(
            input.position(),
            0,
            "model-backed work does not read composer input as CLI commands"
        );
        let diagnostic = std::str::from_utf8(&error).unwrap();
        let captured = std::str::from_utf8(&output).unwrap();
        for private in [
            FILE,
            CONTENT,
            "fixture prompt",
            ABORTED_GOAL,
            DENIED_FILE,
            "fixture write",
            STDIN,
        ] {
            assert!(
                !captured.contains(private),
                "{private} leaked into frontend events"
            );
        }
        assert!(!diagnostic.contains(STDIN));
        let mut reader =
            JsonlEventReader::new(output.as_slice(), NonZeroUsize::new(65536).unwrap());
        let mut ids = None;
        let mut file_reads = 0;
        let mut outcome = None;
        while let Some(frame) = reader.next_event().unwrap() {
            assert!(
                outcome.is_none(),
                "terminal outcome must be singular and last"
            );
            match frame.event {
                StreamEvent::TurnStarted { task_id, turn_id } => {
                    assert!(ids.replace((task_id, turn_id)).is_none());
                }
                StreamEvent::TaskActivityRecorded {
                    task_id,
                    turn_id,
                    kind: TaskActivityKind::FileRead,
                    ..
                } => {
                    assert_eq!(ids.as_ref(), Some(&(task_id, turn_id)));
                    file_reads += 1;
                }
                StreamEvent::TaskOutcome {
                    task_id,
                    turn_id,
                    outcome: value,
                } => {
                    assert_eq!(ids.as_ref(), Some(&(task_id, turn_id)));
                    outcome = Some(value);
                }
                _ => {}
            }
        }
        match expected {
            TaskInvocationOutcome::Failed => {
                let cause = result.expect_err("workspace mutation must be denied");
                assert!(matches!(
                    cause
                        .get_ref()
                        .and_then(|error| error
                            .downcast_ref::<crate::contracts::goal_turn::GoalTurnError>()),
                    Some(
                        crate::contracts::goal_turn::GoalTurnError::PermissionDenied {
                            action: "create_file"
                        }
                    )
                ));
                // A host-policy error must never be reported as task success.
                assert!(outcome.is_none() || outcome == Some(TaskInvocationOutcome::Failed));
            }
            TaskInvocationOutcome::Cancelled => {
                assert_eq!(result.unwrap(), 130, "{diagnostic}");
                assert_eq!(outcome, Some(TaskInvocationOutcome::Cancelled));
            }
            TaskInvocationOutcome::Succeeded => {
                assert_eq!(result.unwrap(), 0, "{diagnostic}");
                assert_eq!(outcome, Some(TaskInvocationOutcome::Succeeded));
            }
            TaskInvocationOutcome::Paused => unreachable!(),
        }
        assert_eq!(
            file_reads,
            usize::from(expected == TaskInvocationOutcome::Succeeded)
        );
        (ids.unwrap(), binding.take().unwrap())
    };

    let (cancelled_ids, cancelled_flag) = run(ABORTED_GOAL, TaskInvocationOutcome::Cancelled);
    let (fresh_ids, fresh_flag) = run(GOAL, TaskInvocationOutcome::Succeeded);
    let (denied_ids, _) = run(DENIED_GOAL, TaskInvocationOutcome::Failed);
    assert_ne!(denied_ids.0, fresh_ids.0);
    assert!(!fixture.path().join(DENIED_FILE).exists());
    assert_ne!(cancelled_ids.0, fresh_ids.0);
    assert_ne!(cancelled_ids.1, fresh_ids.1);
    assert!(!Arc::ptr_eq(&cancelled_flag, &fresh_flag));

    let requests = server.join().expect("finish fixture requests");
    assert_eq!(requests.len(), 3);
    for (index, request) in requests.into_iter().enumerate() {
        let literal_goal = if index < 2 { GOAL } else { DENIED_GOAL };
        let header_end = request
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
            .unwrap();
        let body: Value = serde_json::from_slice(&request[header_end + 4..]).unwrap();
        assert_eq!(body["model"], "fixture-model");
        assert!(
            body["messages"].as_array().unwrap().iter().any(|message| {
                message["content"]
                    .as_str()
                    .is_some_and(|content| content.contains(literal_goal))
            }),
            "the multiline frontend goal must remain model data"
        );
        let serialized = body.to_string();
        assert!(!serialized.contains(ABORTED_GOAL));
        assert!(!serialized.contains(ROOT_GUIDANCE));
        assert!(!serialized.contains(NESTED_GUIDANCE));
        assert_eq!(serialized.contains(CONTENT), index == 1);
    }
    assert_eq!(fs::read_to_string(&file).unwrap(), CONTENT);
    assert_eq!(fs::read_dir(fixture.path()).unwrap().count(), 3);
    assert_eq!(
        fs::read_dir(fixture.path().join("nested")).unwrap().count(),
        1
    );
}
