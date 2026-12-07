#![cfg(feature = "tui")]

use std::path::Path;
use std::process::{Command, Output};

fn inspect(workspace: &Path, checkpoint: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_krypper-tui"))
        .current_dir(workspace)
        .arg("--inspect-checkpoint")
        .arg(checkpoint)
        .output()
        .unwrap()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod supported {
    use super::*;
    use krypper::task_lifecycle::{TaskSession, TaskState, MAX_TASK_SESSION_CHECKPOINT_BYTES};
    use std::fs;

    #[test]
    fn authorized_file_prints_copyable_saved_identity_without_running_or_writing() {
        let workspace = tempfile::tempdir().unwrap();
        let checkpoint = workspace.path().join("saved task.json");
        let mut session = TaskSession::new_in_workspace(workspace.path()).unwrap();
        let task = session.create_task("PRIVATE_GOAL");
        task.transition(TaskState::Running).unwrap();
        let task_id = task.id();
        let bytes = session.export_checkpoint().unwrap();
        fs::write(&checkpoint, &bytes).unwrap();

        let result = inspect(workspace.path(), Path::new("saved task.json"));
        assert!(result.status.success(), "{:?}", result.stderr);
        assert!(result.stderr.is_empty());
        assert_eq!(
            String::from_utf8(result.stdout).unwrap(),
            format!(
                "Session ID: {}\nTask ID: {task_id}\nRecorded state: running (saved; not resumed)\n",
                session.id(),
            )
        );
        assert_eq!(fs::read(&checkpoint).unwrap(), bytes);
        assert_eq!(fs::read_dir(workspace.path()).unwrap().count(), 1);

        let other = tempfile::tempdir().unwrap();
        assert_rejected(inspect(other.path(), &checkpoint));
        assert_eq!(fs::read(&checkpoint).unwrap(), bytes);
    }

    #[test]
    fn invalid_or_nonregular_file_has_no_summary_or_private_diagnostic() {
        let workspace = tempfile::tempdir().unwrap();
        let file = workspace.path().join("PRIVATE_FILENAME.json");
        fs::write(&file, b"PRIVATE_CONTENT").unwrap();
        assert_rejected(inspect(workspace.path(), &file));

        let oversized = fs::File::create(&file).unwrap();
        oversized
            .set_len((MAX_TASK_SESSION_CHECKPOINT_BYTES + 1) as u64)
            .unwrap();
        assert_rejected(inspect(workspace.path(), &file));
        assert_rejected(inspect(workspace.path(), workspace.path()));
        assert_rejected(inspect(workspace.path(), Path::new("PRIVATE_MISSING_FILE")));
    }

    fn assert_rejected(result: Output) {
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
        let diagnostic = String::from_utf8(result.stderr).unwrap();
        assert!(diagnostic.contains("checkpoint"), "{diagnostic:?}");
        assert!(!diagnostic.contains("PRIVATE_"), "{diagnostic:?}");
        assert!(!diagnostic.contains('\x1b'), "{diagnostic:?}");
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[test]
fn unsupported_host_refuses_before_opening_input() {
    let workspace = tempfile::tempdir().unwrap();
    let result = inspect(workspace.path(), Path::new("no-such-checkpoint"));
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
    assert!(String::from_utf8(result.stderr)
        .unwrap()
        .contains("available only on Linux and macOS"));
}

#[test]
fn inspection_cannot_be_combined_with_terminal_takeover() {
    let result = Command::new(env!("CARGO_BIN_EXE_krypper-tui"))
        .args(["--take-terminal", "--inspect-checkpoint", "saved.json"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
    assert!(String::from_utf8(result.stderr)
        .unwrap()
        .contains("standalone terminal"));
}
