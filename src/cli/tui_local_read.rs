//! Narrow task host entry for the interactive frontend's local read pilot.

use crate::task_lifecycle::TaskSession;
use crate::tools::{capture_workspace_root_at, WorkspaceRoot};
use std::io::{self, Write};
use std::path::{Component, Path};
use std::sync::Arc;

/// A workspace captured before terminal takeover. Reads cannot silently bind
/// to a replacement directory or to a changed symlink target.
#[derive(Clone)]
pub struct LocalReadWorkspace(Arc<WorkspaceRoot>);

impl LocalReadWorkspace {
    pub fn capture(path: &Path) -> io::Result<Self> {
        if !cfg!(any(target_os = "linux", target_os = "macos")) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "local frontend tasks require a supported workspace backend",
            ));
        }
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected an absolute workspace",
            ));
        }
        capture_workspace_root_at(path)
            .map(|root| Self(Arc::new(root)))
            .map_err(|_| io::Error::other("could not capture selected workspace"))
    }

    pub fn validate_path(path: &str) -> io::Result<()> {
        if path.is_empty()
            || path.len() > 4096
            || path.chars().any(char::is_control)
            || !Path::new(path)
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a bounded relative file path",
            ));
        }
        Ok(())
    }
}

/// Run one caller-directed workspace read through the regular task host.
///
/// The frontend supplies only a UTF-8 relative path and a captured workspace.
/// Output is the existing metadata-only JSONL history and terminal outcome,
/// never the file text or the human CLI report. A nonzero return is not a
/// success, and setup errors may return without a terminal event. No provider,
/// saved configuration, checkpoint, or extra action is selected by this API.
pub fn run_tui_local_read(
    workspace: &LocalReadWorkspace,
    relative_path: &str,
    events: &mut dyn Write,
) -> io::Result<i32> {
    LocalReadWorkspace::validate_path(relative_path)?;
    // Encode the single path as data in the existing CLI action grammar.
    // Never interpret a frontend-supplied line as an action or a shell command.
    let path = serde_json::to_string(relative_path).map_err(io::Error::other)?;
    let input = format!("read {path}\ncomplete\n");
    let args = [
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
    let session = TaskSession::with_workspace_root(Arc::clone(&workspace.0));
    super::task::run_pinned_local_task(&args, &mut input.as_bytes(), events, session)
}
