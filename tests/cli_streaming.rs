#[path = "../src/test_support.rs"]
mod test_support;

use std::fs;
use std::io::{BufRead, Read, Write};
use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use test_support::TempDir;

struct TestCommand {
    command: Command,
    _config_root: TempDir,
}

impl Deref for TestCommand {
    type Target = Command;

    fn deref(&self) -> &Self::Target {
        &self.command
    }
}

impl DerefMut for TestCommand {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.command
    }
}

fn command(cwd: &Path, args: &[&str]) -> TestCommand {
    let mut command = Command::new(env!("CARGO_BIN_EXE_krypper"));
    command.current_dir(cwd);
    let config_root = TempDir::with_prefix("krypper-cli-streaming-config-");
    command.env("KRYPPER_CONFIG", config_root.path().join("config.toml"));
    command.env("XDG_CONFIG_HOME", config_root.path().join("xdg-config"));
    command.env("HOME", config_root.path().join("home"));
    command.env("USERPROFILE", config_root.path().join("home"));
    command.args(args);
    TestCommand {
        command,
        _config_root: config_root,
    }
}

fn run_with_input(cwd: &Path, args: &[&str], input: &[u8]) -> Output {
    let mut command = command(cwd, args);
    let mut child: Child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start Krypper");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(input)
        .expect("write test input");
    child.wait_with_output().expect("wait for Krypper")
}

fn stdout(output: &Output) -> &str {
    std::str::from_utf8(&output.stdout).expect("UTF-8 stdout")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn task_json_checkpoint_survives_disconnected_event_consumer_and_resume_does_not_replay_actions() {
    let temporary = TempDir::new();
    let workspace = temporary.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let checkpoint = temporary.path().join("checkpoint.json");

    let mut command = command(
        &workspace,
        &[
            "task",
            "--json",
            "--no-config",
            "--goal",
            "save before reporting the pause",
            "--max-actions",
            "3",
            "--checkpoint-out",
            checkpoint.to_str().unwrap(),
        ],
    );
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start Krypper with a disconnected event consumer");
    drop(child.stdout.take());
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(b"create first.txt first action\ncontinue\n")
        .expect("write caller-directed task input");
    let mut disconnected_error = String::new();
    child
        .stderr
        .take()
        .expect("piped stderr")
        .read_to_string(&mut disconnected_error)
        .expect("read bounded diagnostic");
    let disconnected_status = child.wait().expect("wait for Krypper");

    assert_eq!(disconnected_status.code(), Some(1));
    assert!(
        disconnected_error.contains("error:"),
        "{disconnected_error}"
    );
    assert!(
        !disconnected_error.contains("panicked"),
        "{disconnected_error}"
    );
    assert!(disconnected_error.len() < 1024, "{disconnected_error}");
    assert!(!disconnected_error.contains("Checkpoint saved:"));
    assert_eq!(
        fs::read_to_string(workspace.join("first.txt")).unwrap(),
        "first action"
    );

    let checkpoint_bytes = fs::read(&checkpoint).expect("pause checkpoint survives stream failure");
    let checkpoint_json: serde_json::Value = serde_json::from_slice(&checkpoint_bytes).unwrap();
    let task_id = checkpoint_json["tasks"][0]["id"]
        .as_str()
        .expect("checkpoint retains the task ID");

    fs::write(workspace.join("first.txt"), "changed before resume").unwrap();
    let resumed = run_with_input(
        &workspace,
        &[
            "task",
            "--json",
            "--no-config",
            "--resume",
            checkpoint.to_str().unwrap(),
            "--max-actions",
            "3",
        ],
        b"read first.txt\ncreate second.txt after resume\ncomplete done\n",
    );
    assert!(resumed.status.success(), "{}", stderr(&resumed));
    let events: Vec<serde_json::Value> = stdout(&resumed)
        .lines()
        .map(|line| serde_json::from_str(line).expect("every stdout line is a JSON event"))
        .collect();
    assert_eq!(events.len(), 1, "{}", stdout(&resumed));
    assert_eq!(events[0]["task_id"], task_id);
    assert!(stderr(&resumed).contains("changed before resume"));
    assert_eq!(
        fs::read_to_string(workspace.join("first.txt")).unwrap(),
        "changed before resume"
    );
    assert_eq!(
        fs::read_to_string(workspace.join("second.txt")).unwrap(),
        "after resume"
    );
}

#[test]
fn task_event_failure_does_not_panic_when_stderr_is_disconnected() {
    let temporary = TempDir::new();
    let workspace = temporary.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let checkpoint = temporary.path().join("checkpoint.json");

    let mut command = command(
        &workspace,
        &[
            "task",
            "--stream-events-jsonl",
            "--no-config",
            "--goal",
            "save before reporting the pause",
            "--max-actions",
            "3",
            "--checkpoint-out",
            checkpoint.to_str().unwrap(),
        ],
    );
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start Krypper with a disconnected event consumer");
    let mut diagnostic = std::io::BufReader::new(child.stderr.take().expect("piped stderr"));
    let mut stdin = child.stdin.take().expect("piped stdin");
    let mut read_prompt = |expected: &str| {
        let mut output = Vec::new();
        loop {
            let bytes = diagnostic
                .read_until(b'>', &mut output)
                .expect("read prompt before disconnect");
            assert_ne!(bytes, 0, "Krypper exited before {expected}");
            if String::from_utf8_lossy(&output).contains(expected) {
                break;
            }
        }
    };
    read_prompt("action 1/3>");
    stdin
        .write_all(b"create first.txt first action\n")
        .expect("write first caller-directed action");
    read_prompt("action 2/3>");
    drop(diagnostic);
    stdin
        .write_all(b"continue\n")
        .expect("write pause request after stderr disconnect");
    drop(stdin);

    let mut stdout = String::new();
    child
        .stdout
        .take()
        .expect("piped stdout")
        .read_to_string(&mut stdout)
        .expect("read human output");
    let status = child.wait().expect("wait for Krypper");
    assert_eq!(status.code(), Some(1), "{status}");
    assert!(stdout.contains("Permission mode:"));
    assert!(
        checkpoint.exists(),
        "checkpoint must outlive stream failure"
    );
    assert_eq!(
        fs::read_to_string(workspace.join("first.txt")).unwrap(),
        "first action"
    );
}
