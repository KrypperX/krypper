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
