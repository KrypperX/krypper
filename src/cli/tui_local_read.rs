//! Narrow task host entry for the interactive frontend's local read pilot.

use crate::task_lifecycle::TaskSession;
use crate::tools::{capture_workspace_root_at, WorkspaceRoot};
use std::io::{self, Write};
use std::path::{Component, Path};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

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

/// A cancellation request scoped to exactly one local read invocation.
///
/// A request does not mean the task finished, and cannot interrupt an OS read
/// already blocked in the filesystem. Observe the host's terminal event.
#[derive(Clone, Default)]
pub struct LocalReadCancellation(Arc<Mutex<CancellationRequest>>);

#[derive(Default)]
struct CancellationRequest {
    requested: bool,
    task_flag: Option<Arc<AtomicBool>>,
}

impl LocalReadCancellation {
    pub fn request(&self) {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.requested = true;
        if let Some(flag) = &state.task_flag {
            flag.store(true, Ordering::SeqCst);
        }
    }

    pub fn requested(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .requested
    }

    fn bind(&self, flag: Arc<AtomicBool>) -> io::Result<()> {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.task_flag.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "local read control has already been bound",
            ));
        }
        if state.requested {
            flag.store(true, Ordering::SeqCst);
        }
        state.task_flag = Some(flag);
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
    run_tui_local_read_cancellable(
        workspace,
        relative_path,
        events,
        &LocalReadCancellation::default(),
    )
}

/// Run the bounded read with a fresh control; never reuse a control for a later
/// invocation. The existing task host decides whether cancellation was observed.
pub fn run_tui_local_read_cancellable(
    workspace: &LocalReadWorkspace,
    relative_path: &str,
    events: &mut dyn Write,
    cancellation: &LocalReadCancellation,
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
    super::task::run_pinned_local_task(
        &args,
        &mut input.as_bytes(),
        events,
        session,
        &|flag| cancellation.bind(flag),
        false,
    )
}

/// Run one explicitly selected local Ollama task through the pinned host.
/// This supports registered workspace reads only. It cannot request a new
/// grant, select another endpoint, load saved settings or read terminal input.
/// Automatic project guidance is disabled; file content requires an explicit read.
/// This adapter does not authenticate the process serving the local endpoint.
/// Callers must independently trust that endpoint and use a disposable workspace:
/// a permitted read can send its contents to the service. The event sink receives metadata,
/// not raw provider replies or workspace contents.
pub fn run_tui_local_model_read_only(
    workspace: &LocalReadWorkspace,
    model: &str,
    goal: &str,
    events: &mut dyn Write,
    cancellation: &LocalReadCancellation,
) -> io::Result<i32> {
    validate_tui_local_model_name(model)?;
    if goal.trim().is_empty()
        || goal.len() > 4096
        || goal
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\t'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a bounded local model goal",
        ));
    }
    let args = [
        "--no-config",
        "--permission-mode",
        "ask",
        "--provider",
        "ollama",
        "--model",
        model,
        "--goal",
        goal,
        "--max-actions",
        "2",
        "--json",
        "--task-start-event",
        "--task-history-events",
        "--task-outcome-events",
    ]
    .map(std::ffi::OsString::from);
    let session = TaskSession::with_workspace_root(Arc::clone(&workspace.0));
    super::task::run_pinned_local_task(
        &args,
        &mut io::empty(),
        events,
        session,
        &|flag| cancellation.bind(flag),
        true,
    )
}

/// Validate a local pilot model before starting a task.
fn validate_tui_local_model_name(model: &str) -> io::Result<()> {
    crate::brain::validate_model_name_for_provider(model, crate::brain::ModelProvider::Ollama)
        .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
    // The pilot accepts local names/tags, not endpoint-like strings or paths.
    if !model
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        || !model
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || b"-._/:".contains(&ch))
        || model.contains("://")
        || model.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a local Ollama model name",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn local_model_pilot_rejects_invalid_goal_and_model_before_binding() {
        let root = crate::test_support::TempDir::with_prefix("krypper-tui-invalid-goal-");
        let workspace = LocalReadWorkspace::capture(root.path()).unwrap();
        let long_goal = "x".repeat(4097);
        for (model, goal) in [
            ("fixture", ""),
            ("fixture", "bad\0goal"),
            ("fixture", long_goal.as_str()),
            ("https://example.invalid", "goal"),
        ] {
            let control = LocalReadCancellation::default();
            let mut output = Vec::new();
            let error =
                run_tui_local_model_read_only(&workspace, model, goal, &mut output, &control)
                    .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(output.is_empty());
            assert!(control.0.lock().unwrap().task_flag.is_none());
        }
    }

    #[test]
    fn cancellation_after_binding_updates_the_active_task_flag() {
        let control = LocalReadCancellation::default();
        let request_handle = control.clone();
        let active = Arc::new(AtomicBool::new(false));
        control.bind(Arc::clone(&active)).unwrap();
        assert!(!control.requested());
        assert!(!active.load(Ordering::SeqCst));

        request_handle.request();

        assert!(control.requested());
        assert!(active.load(Ordering::SeqCst));

        let subsequent = LocalReadCancellation::default();
        let subsequent_flag = Arc::new(AtomicBool::new(false));
        subsequent.bind(Arc::clone(&subsequent_flag)).unwrap();
        assert!(!subsequent.requested());
        assert!(!subsequent_flag.load(Ordering::SeqCst));
    }
}
