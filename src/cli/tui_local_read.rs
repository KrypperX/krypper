//! Narrow task host entry for the interactive frontend's local read pilot.

use std::io::{self, Write};
use std::path::{Component, Path};

/// Run one caller-directed workspace read through the regular task host.
///
/// The frontend supplies only a UTF-8 relative path and an absolute workspace.
/// Output is the existing metadata-only JSONL history and terminal outcome,
/// never the file text or the human CLI report. A nonzero return is not a
/// success, and setup errors may return without a terminal event. No provider,
/// saved configuration, checkpoint, or extra action is selected by this API.
pub fn run_tui_local_read(
    workspace: &Path,
    relative_path: &str,
    events: &mut dyn Write,
) -> io::Result<i32> {
    if !cfg!(any(target_os = "linux", target_os = "macos")) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "local frontend tasks require a supported workspace backend",
        ));
    }
    if !workspace.is_absolute()
        || relative_path.is_empty()
        || relative_path.len() > 4096
        || relative_path.chars().any(char::is_control)
        || !Path::new(relative_path)
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an absolute workspace and a bounded relative file path",
        ));
    }

    // Encode the single path as data in the existing CLI action grammar.
    // Never interpret a frontend-supplied line as an action or a shell command.
    let path = serde_json::to_string(relative_path).map_err(io::Error::other)?;
    let input = format!("read {path}\ncomplete\n");
    let args = [
        "--workspace".into(),
        workspace.as_os_str().to_owned(),
        "--goal".into(),
        "Read a workspace file".into(),
        "--max-actions".into(),
        "2".into(),
        "--no-config".into(),
        "--permission-mode".into(),
        "ask".into(),
        "--json".into(),
        "--task-outcome-events".into(),
        "--task-history-events".into(),
    ];
    super::task::run_task(&args, &mut input.as_bytes(), events, &mut io::sink())
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use crate::streaming::{StreamEnvelope, StreamEvent, TaskInvocationOutcome};
    use crate::task_lifecycle::TaskActivityKind;

    fn read(workspace: &Path, relative_path: &str) -> (i32, String, Vec<StreamEnvelope>) {
        let mut output = Vec::new();
        let code = run_tui_local_read(workspace, relative_path, &mut output).unwrap();
        let output = String::from_utf8(output).unwrap();
        let events = output
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        (code, output, events)
    }

    #[test]
    fn real_read_is_recorded_once_without_exposing_path_or_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = "ข้อมูล \"test\".txt";
        let contents = "private local text";
        std::fs::write(dir.path().join(path), contents).unwrap();
        let (code, output, events) = read(dir.path(), path);
        assert_eq!(code, 0);
        assert!(!output.contains("ข้อมูล"));
        assert!(!output.contains(contents));
        let reads: Vec<_> = events
            .iter()
            .filter_map(|event| match &event.event {
                StreamEvent::TaskActivityRecorded {
                    task_id,
                    turn_id,
                    kind: TaskActivityKind::FileRead,
                    ..
                } => Some((task_id, turn_id)),
                _ => None,
            })
            .collect();
        let Some(StreamEvent::TaskOutcome {
            task_id,
            turn_id,
            outcome: TaskInvocationOutcome::Succeeded,
        }) = events.last().map(|event| &event.event)
        else {
            panic!("missing terminal success: {events:?}");
        };
        assert_eq!(reads, [(task_id, turn_id)]);
        assert_eq!(
            std::fs::read_to_string(dir.path().join(path)).unwrap(),
            contents
        );
    }

    #[test]
    fn missing_file_is_not_reported_as_success() {
        let dir = tempfile::tempdir().unwrap();
        let (code, _, events) = read(dir.path(), "missing.txt");
        assert_ne!(code, 0);
        assert!(matches!(
            events.last().map(|event| &event.event),
            Some(StreamEvent::TaskOutcome {
                outcome: TaskInvocationOutcome::Failed,
                ..
            })
        ));
        assert!(!events.iter().any(|event| matches!(
            event.event,
            StreamEvent::TaskActivityRecorded {
                kind: TaskActivityKind::FileRead,
                ..
            }
        )));
    }

    #[test]
    fn selected_path_cannot_read_through_a_symlink_outside_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("outside.txt");
        let contents = "outside workspace";
        std::fs::write(&target, contents).unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("link.txt")).unwrap();

        let (code, output, events) = read(dir.path(), "link.txt");
        assert_ne!(code, 0);
        assert!(!output.contains(contents));
        assert!(!output.contains("outside.txt"));
        assert!(matches!(
            events.last().map(|event| &event.event),
            Some(StreamEvent::TaskOutcome {
                outcome: TaskInvocationOutcome::Failed,
                ..
            })
        ));
    }

    #[test]
    fn rejects_line_injection_and_outside_paths_before_start() {
        let dir = tempfile::tempdir().unwrap();
        for path in [
            "input\ncreate unexpected.txt surprise",
            "../outside",
            "/tmp/file",
            "",
        ] {
            let mut output = Vec::new();
            let error = run_tui_local_read(dir.path(), path, &mut output).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(output.is_empty());
        }
        assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
    }
}
