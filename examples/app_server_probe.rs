//! Opt-in local example. It only launches the probe co-built in Cargo's
//! output directory; it does not search PATH or accept an executable path.

#[path = "app_server_probe/client.rs"]
mod client;

use rejentt::frontend::FRONTEND_PROTOCOL_VERSION;
use std::io::{BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(5);
const CLEANUP_BUDGET: Duration = Duration::from_secs(1);
const POLL: Duration = Duration::from_millis(5);

fn sibling_probe() -> Option<PathBuf> {
    let example = std::env::current_exe().ok()?;
    let directory = example.parent()?;
    // A relocated example must not search other locations.
    if directory.file_name()? != "examples" {
        return None;
    }
    Some(directory.parent()?.join(format!(
        "rejentt-app-server{}",
        std::env::consts::EXE_SUFFIX
    )))
}

fn launch(probe: PathBuf) -> std::io::Result<Child> {
    Command::new(probe)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
}

#[derive(Debug, PartialEq, Eq)]
enum ProbeFailure {
    StreamSetup,
    HandshakeFailed,
    ChildFailed,
    Deadline,
    CleanupFailed,
}

fn kill_and_reap(child: &mut Child, original: ProbeFailure) -> ProbeFailure {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return original;
    }
    let _ = child.kill();
    let deadline = Instant::now() + CLEANUP_BUDGET;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return original,
            Ok(None) if Instant::now() < deadline => thread::sleep(POLL),
            _ => return ProbeFailure::CleanupFailed,
        }
    }
}

fn verify_child(mut child: Child, timeout: Duration) -> Result<(), ProbeFailure> {
    let deadline = Instant::now() + timeout;
    let pipes = child.stdin.take().zip(child.stdout.take());
    let Some((mut stdin, stdout)) = pipes else {
        return Err(kill_and_reap(&mut child, ProbeFailure::StreamSetup));
    };
    let (send, receive) = mpsc::sync_channel(1);
    let worker = thread::Builder::new().spawn(move || {
        let request = client::Initialize {
            request_id: 1,
            version: FRONTEND_PROTOCOL_VERSION,
            method: "initialize",
            optional_capabilities: &[],
        };
        let written = stdin.write_all(&request.encode());
        drop(stdin);
        // Capacity one prevents the BufReader from fetching beyond the
        // canonical bounded frame plus the one-byte extra-output check.
        let accepted = written.is_ok()
            && client::verify_initialize(BufReader::with_capacity(1, stdout), request.request_id)
                .is_ok();
        let _ = send.send(accepted);
    });
    if worker.is_err() {
        return Err(kill_and_reap(&mut child, ProbeFailure::StreamSetup));
    }
    await_child(&mut child, receive, deadline)
}

fn await_child(
    child: &mut Child,
    receive: Receiver<bool>,
    deadline: Instant,
) -> Result<(), ProbeFailure> {
    // The I/O worker owns only pipes. Never join it on the caller's
    // deadline path, including when a pipe fails to produce EOF.
    let mut exited: Option<ExitStatus> = None;
    let mut accepted = false;
    loop {
        if Instant::now() >= deadline {
            return Err(kill_and_reap(child, ProbeFailure::Deadline));
        }
        if exited.is_none() {
            match child.try_wait() {
                Ok(status) => exited = status,
                Err(_) => return Err(kill_and_reap(child, ProbeFailure::ChildFailed)),
            }
        }
        if exited.is_some_and(|status| !status.success()) {
            return Err(ProbeFailure::ChildFailed);
        }
        if !accepted {
            match receive.try_recv() {
                Ok(true) => accepted = true,
                Ok(false) | Err(TryRecvError::Disconnected) => {
                    return Err(kill_and_reap(child, ProbeFailure::HandshakeFailed));
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if exited.is_some() && accepted {
            return Ok(());
        }
        thread::sleep(POLL);
    }
}

fn main() -> ExitCode {
    if std::env::args_os().len() != 1 {
        eprintln!("App Server probe example accepts no arguments");
        return ExitCode::FAILURE;
    }
    let Some(probe) = sibling_probe() else {
        eprintln!("Run this example from its trusted Cargo build directory");
        return ExitCode::FAILURE;
    };
    let Ok(child) = launch(probe) else {
        eprintln!("Could not start the co-built App Server probe; build both targets");
        return ExitCode::FAILURE;
    };
    match verify_child(child, TIMEOUT) {
        Ok(()) => {
            println!("App Server probe ready: initialize-only, no task capabilities");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("App Server probe did not verify: {error:?}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "only launched as the owned stalled-child fixture"]
    fn owned_stall() {
        thread::sleep(Duration::from_secs(30));
    }

    #[test]
    fn stalled_direct_child_returns_after_the_deadline() {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .env_clear()
            .args(["--ignored", "--exact", "tests::owned_stall"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // Model a worker which has not delivered an I/O result. Discard the
        // Rust harness's own stdout so this is a deadline/cleanup test rather
        // than a real handshake test (covered by the co-built example).
        let (_pending, receive) = mpsc::sync_channel(1);
        assert_eq!(
            await_child(
                &mut child,
                receive,
                Instant::now() + Duration::from_millis(100)
            ),
            Err(ProbeFailure::Deadline)
        );
        assert!(child.try_wait().unwrap().is_some());
    }
}
