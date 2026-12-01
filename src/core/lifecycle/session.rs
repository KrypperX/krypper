//! Task session state, its snapshots and the workspace operations it performs.
//!
//! `TaskSession` owns task creation order, the captured workspace root and per-task process
//! grants. Snapshots are immutable views used by readers and checkpoints.

use super::errors::{
    TaskSessionWorkspaceError, WorkspaceCreateDirectoryError, WorkspaceGuidanceReadError,
    WorkspaceListError, WorkspaceReadError, WorkspaceReplaceError, WorkspaceSearchError,
    WorkspaceSearchLocation, WorkspaceWriteError,
};
use super::process_authorization::{
    launch_command_matches_intent, start_if_authorized, GrantExpiry, GrantMode, GrantScope,
    ProcessGrant, ProcessGrantState, ProcessIntent, ProcessStartError,
};
use crate::core::task::{
    Task, TaskActivityEvent, TaskHistoryEvent, TaskState, TransitionError, TurnActivitySummary,
    TurnCompletionError, TurnOutcome, TurnState, WorkspaceRevisionFence,
};
use crate::tools::{
    apply_patch_file_at_with_revision, capture_workspace_root,
    capture_workspace_root_at_with_error, create_directory_at, create_text_file_at,
    list_task_directory_names_at, read_project_guidance_at, read_root_agents_md_at,
    read_text_file_at, replace_text_file_at_with_revision, search_text_files_at,
    search_tree_text_files_at, FileIdentity, PatchEvidence, WorkspaceRoot,
};
use krypper_sandbox::{SpawnAuthorizationGate, SpawnGateError};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLockWriteGuard};
use std::time::Duration;
use uuid::Uuid;

/// A creation-ordered collection of tasks with a stable session identifier.
#[derive(Debug)]
pub struct TaskSession {
    pub(super) id: Uuid,
    pub(super) workspace_root: Option<Arc<WorkspaceRoot>>,
    pub(super) tasks: Vec<Task>,
    pub(super) process_grants:
        Mutex<std::collections::HashMap<Uuid, Arc<Mutex<ProcessGrantState>>>>,
    /// Ephemeral host-selected mode snapshots. They are never checkpointed or restored.
    pub(super) permission_modes:
        Arc<Mutex<std::collections::HashMap<Uuid, TaskPermissionSnapshot>>>,
    #[cfg(test)]
    pub(super) test_process_results: std::cell::RefCell<
        std::collections::HashMap<Uuid, std::collections::VecDeque<crate::ProcessResult>>,
    >,
    #[cfg(test)]
    pub(super) test_process_filters:
        std::cell::RefCell<std::collections::HashMap<Uuid, Vec<Option<String>>>>,
}

#[derive(Debug)]
pub(super) struct TaskPermissionSnapshot {
    mode: crate::tools::permission_policy::PermissionMode,
    full_access_confirmed: bool,
    generation: u64,
    task_cancellation: Arc<AtomicBool>,
    active_host_cancellation: Option<Arc<AtomicBool>>,
    host_process_recovery_hold: bool,
}

struct ProcessGrantSpec {
    mode: GrantMode,
    scope: GrantScope,
    exact_filter: Option<String>,
    expiry: Option<GrantExpiry>,
    read_only_exec: Option<crate::tools::process::OfflineReadOnlyExecRequest>,
    source_grant_id: Option<Uuid>,
}

/// An immutable view of the current identifiers and states in a task session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskSessionSnapshot {
    id: Uuid,
    tasks: Vec<TaskSnapshot>,
}

impl TaskSessionSnapshot {
    /// Returns the stable identifier of the task session.
    pub fn id(&self) -> Uuid {
        self.id
    }

    /// Returns task snapshots in their session creation order.
    pub fn tasks(&self) -> &[TaskSnapshot] {
        &self.tasks
    }
}

/// An immutable view of one task's state, turns, and history sequence positions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskSnapshot {
    id: Uuid,
    state: TaskState,
    lifecycle_sequence_high_water: u64,
    activity_sequence_high_water: u64,
    turns: Vec<TurnSnapshot>,
}

impl TaskSnapshot {
    /// Returns the stable identifier of the task.
    pub fn id(&self) -> Uuid {
        self.id
    }

    /// Returns the current lifecycle state of the task.
    pub fn state(&self) -> TaskState {
        self.state
    }

    /// Returns the last sequence number in this task's combined lifecycle history.
    ///
    /// This one-based sequence is independent of the activity history sequence and is zero when
    /// the combined lifecycle history is empty.
    pub fn lifecycle_sequence_high_water(&self) -> u64 {
        self.lifecycle_sequence_high_water
    }

    /// Returns the last sequence number in this task's metadata-only activity history.
    ///
    /// This one-based sequence is independent of the lifecycle history sequence and is zero when
    /// the activity history is empty.
    pub fn activity_sequence_high_water(&self) -> u64 {
        self.activity_sequence_high_water
    }

    /// Returns turn snapshots in their task creation order.
    pub fn turns(&self) -> &[TurnSnapshot] {
        &self.turns
    }
}

/// An immutable view of one task-owned turn's identifier and current state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TurnSnapshot {
    id: Uuid,
    state: TurnState,
}

impl TurnSnapshot {
    /// Returns the stable identifier of the turn.
    pub fn id(&self) -> Uuid {
        self.id
    }

    /// Returns the current lifecycle state of the turn.
    pub fn state(&self) -> TurnState {
        self.state
    }
}

impl TaskSession {
    /// Creates an empty task session.
    pub fn new() -> Self {
        Self {
            id: Uuid::new_v4(),
            workspace_root: None,
            tasks: Vec::new(),
            process_grants: Default::default(),
            permission_modes: Arc::new(Mutex::default()),
            #[cfg(test)]
            test_process_results: Default::default(),
            #[cfg(test)]
            test_process_filters: Default::default(),
        }
    }

    /// Creates an empty task session bound to an explicitly selected workspace directory.
    ///
    /// The directory is canonicalized and captured with the same filesystem identity and path
    /// containment protections used by task workspace actions. Tasks created by this session keep
    /// using that captured directory even if the process current directory later changes. This
    /// opt-in constructor does not change the process current directory. [`Self::new`] retains its
    /// existing behavior of capturing the current directory when each task is created.
    ///
    /// # Errors
    ///
    /// Returns [`TaskSessionWorkspaceErrorKind::CaptureFailed`] if the path cannot be resolved,
    /// opened, or verified as a directory, and [`TaskSessionWorkspaceErrorKind::PlatformUnavailable`]
    /// when native workspace containment is not implemented on the current platform.
    ///
    /// # Example
    ///
    /// ```
    /// use krypper::task_lifecycle::TaskSession;
    ///
    /// fn main() -> Result<(), Box<dyn std::error::Error>> {
    ///     let mut session = TaskSession::new_in_workspace(".")?;
    ///     let task_id = session.create_task("Summarize the selected workspace").id();
    ///     assert!(session.get_task(task_id).is_some());
    ///     Ok(())
    /// }
    /// ```
    pub fn new_in_workspace(
        workspace_path: impl AsRef<Path>,
    ) -> Result<Self, TaskSessionWorkspaceError> {
        let workspace_root = capture_workspace_root_at_with_error(workspace_path.as_ref())
            .map_err(TaskSessionWorkspaceError::from)?;
        Ok(Self {
            id: Uuid::new_v4(),
            workspace_root: Some(Arc::new(workspace_root)),
            tasks: Vec::new(),
            process_grants: Default::default(),
            permission_modes: Arc::new(Mutex::default()),
            #[cfg(test)]
            test_process_results: Default::default(),
            #[cfg(test)]
            test_process_filters: Default::default(),
        })
    }

    /// Returns the stable session identifier.
    pub fn id(&self) -> Uuid {
        self.id
    }

    /// Installs the host-selected, task-local permission snapshot.
    ///
    /// The Full Access confirmation is intentionally ephemeral and must be supplied by a
    /// trusted host interaction for this task. Restored checkpoints have no snapshot and must
    /// be configured again by the host.
    pub(crate) fn set_task_permission_mode(
        &self,
        task_id: Uuid,
        mode: crate::tools::permission_policy::PermissionMode,
        full_access_confirmed: bool,
    ) -> Result<(), &'static str> {
        if self.get_task(task_id).is_none() {
            return Err("task not found");
        }
        if (mode == crate::tools::permission_policy::PermissionMode::FullAccess)
            != full_access_confirmed
        {
            return Err("Full Access requires a trusted per-task confirmation");
        }
        let mut snapshots = self
            .permission_modes
            .lock()
            .map_err(|_| "task permission state is unavailable")?;
        let changed = snapshots.get(&task_id).is_none_or(|snapshot| {
            snapshot.mode != mode || snapshot.full_access_confirmed != full_access_confirmed
        });
        if changed {
            if let Some(snapshot) = snapshots.get_mut(&task_id) {
                snapshot.task_cancellation.store(true, Ordering::SeqCst);
                if let Some(cancellation) = snapshot.active_host_cancellation.as_ref() {
                    cancellation.store(true, Ordering::SeqCst);
                }
                snapshot.generation = snapshot.generation.wrapping_add(1).max(1);
                snapshot.mode = mode;
                snapshot.full_access_confirmed = full_access_confirmed;
                snapshot.task_cancellation = Arc::new(AtomicBool::new(false));
            } else {
                snapshots.insert(
                    task_id,
                    TaskPermissionSnapshot {
                        mode,
                        full_access_confirmed,
                        generation: 1,
                        task_cancellation: Arc::new(AtomicBool::new(false)),
                        active_host_cancellation: None,
                        host_process_recovery_hold: false,
                    },
                );
            }
        }
        drop(snapshots);
        if changed {
            self.revoke_offline_cargo_tests(task_id)?;
        }
        Ok(())
    }

    /// Returns the task-scoped cancellation flag used by the CLI signal handler and host runner.
    pub(crate) fn task_cancellation_flag(&self, task_id: Uuid) -> Option<Arc<AtomicBool>> {
        self.permission_modes
            .lock()
            .ok()?
            .get(&task_id)
            .map(|snapshot| Arc::clone(&snapshot.task_cancellation))
    }

    /// Returns the cancellation flag for the current, valid process grant.
    ///
    /// The CLI uses this only to attach its scoped interrupt handler to the exact one-shot grant
    /// that is about to be dispatched. Replaced, expired, consumed, or cancelled grants cannot
    /// acquire a new handler.
    pub(crate) fn offline_process_grant_cancellation(
        &self,
        task_id: Uuid,
    ) -> Option<Arc<AtomicBool>> {
        let state = self.process_grants.lock().ok()?.get(&task_id).cloned()?;
        let state = state.lock().ok()?;
        let grant = state.current.as_ref().filter(|grant| {
            grant.task_id == task_id
                && grant.epoch == state.epoch
                && !grant.expired()
                && !grant.consumed
                && !grant
                    .policy
                    .cancellation()
                    .load(std::sync::atomic::Ordering::SeqCst)
        })?;
        Some(grant.policy.cancellation())
    }

    /// Reports whether the host has requested cancellation for this task.
    pub(crate) fn task_cancellation_requested(&self, task_id: Uuid) -> bool {
        self.task_cancellation_flag(task_id)
            .is_some_and(|cancellation| cancellation.load(Ordering::SeqCst))
    }

    pub(crate) fn task_has_confirmed_full_access(&self, task_id: Uuid) -> bool {
        self.permission_modes.lock().ok().is_some_and(|snapshots| {
            snapshots.get(&task_id).is_some_and(|snapshot| {
                snapshot.mode == crate::tools::permission_policy::PermissionMode::FullAccess
                    && snapshot.full_access_confirmed
            })
        })
    }

    /// Returns an immutable, on-demand view of the session's current task and turn state.
    ///
    /// The snapshot contains only the session, task, and turn identifiers and states, plus each
    /// task's independent combined-lifecycle and metadata-only activity sequence high-water
    /// values. A high-water value is zero when its history is empty. Creating a snapshot does not
    /// consume history or change session state, and the snapshot exposes no task descriptions,
    /// outcomes, prompts, provider data, workspace information, credentials, or secrets.
    ///
    /// ```
    /// use krypper::task_lifecycle::{TaskSession, TaskState};
    ///
    /// let mut session = TaskSession::new();
    /// let task_id = session.create_task("Summarize the selected workspace").id();
    /// let snapshot = session.snapshot();
    /// let task = &snapshot.tasks()[0];
    /// assert_eq!(task.id(), task_id);
    /// assert_eq!(task.state(), TaskState::Pending);
    /// assert_eq!(task.lifecycle_sequence_high_water(), 0);
    /// ```
    pub fn snapshot(&self) -> TaskSessionSnapshot {
        TaskSessionSnapshot {
            id: self.id,
            tasks: self
                .tasks
                .iter()
                .map(|task| TaskSnapshot {
                    id: task.id,
                    state: task.state,
                    lifecycle_sequence_high_water: task
                        .history
                        .last()
                        .map_or(0, TaskHistoryEvent::sequence),
                    activity_sequence_high_water: task
                        .activity_history
                        .last()
                        .map_or(0, TaskActivityEvent::sequence),
                    turns: task
                        .turns
                        .iter()
                        .map(|turn| TurnSnapshot {
                            id: turn.id,
                            state: turn.state,
                        })
                        .collect(),
                })
                .collect(),
        }
    }

    /// Creates and stores a pending task, returning it for immediate use.
    pub fn create_task(&mut self, description: impl Into<String>) -> &mut Task {
        let workspace_root = match &self.workspace_root {
            Some(root) => Ok(Arc::clone(root)),
            None => capture_workspace_root().map(Arc::new),
        };
        let workspace_revision = match &workspace_root {
            Ok(root) => match root.identity() {
                Ok(identity) => WorkspaceRevisionFence::for_identity(identity),
                Err(_) => Arc::new(WorkspaceRevisionFence::default()),
            },
            Err(_) => Arc::new(WorkspaceRevisionFence::default()),
        };
        self.tasks.push(Task::new_with_workspace_root(
            description,
            workspace_root,
            workspace_revision,
        ));
        self.tasks
            .last_mut()
            .expect("invariant: a task was just appended")
    }

    /// Returns a task in this session by identifier.
    pub fn get_task(&self, task_id: Uuid) -> Option<&Task> {
        self.tasks.iter().find(|task| task.id == task_id)
    }

    /// Returns the exact captured workspace root for trusted in-crate preflight checks.
    #[cfg(target_os = "linux")]
    pub(crate) fn task_workspace_root(
        &self,
        task_id: Uuid,
    ) -> Result<&WorkspaceRoot, &'static str> {
        let task = self.get_task(task_id).ok_or("task not found")?;
        task.workspace_root
            .as_ref()
            .map(Arc::as_ref)
            .map_err(|_| "task workspace is unavailable")
    }

    /// Returns a mutable task in this session by identifier.
    pub fn get_task_mut(&mut self, task_id: Uuid) -> Option<&mut Task> {
        self.tasks.iter_mut().find(|task| task.id == task_id)
    }

    pub(crate) fn read_root_project_guidance(
        &self,
        task_id: Uuid,
    ) -> Result<Option<String>, WorkspaceGuidanceReadError> {
        let root = self
            .get_task(task_id)
            .ok_or(WorkspaceGuidanceReadError::WorkspaceUnavailable)?
            .workspace_root
            .as_ref()
            .map_err(|_| WorkspaceGuidanceReadError::WorkspaceUnavailable)?;
        read_root_agents_md_at(root).map_err(Into::into)
    }

    pub(crate) fn read_project_guidance_for_targets(
        &self,
        task_id: Uuid,
        targets: &[PathBuf],
    ) -> Result<Option<String>, WorkspaceGuidanceReadError> {
        let root = self
            .get_task(task_id)
            .ok_or(WorkspaceGuidanceReadError::WorkspaceUnavailable)?
            .workspace_root
            .as_ref()
            .map_err(|_| WorkspaceGuidanceReadError::WorkspaceUnavailable)?;
        read_project_guidance_at(root, targets).map_err(Into::into)
    }

    /// Completes a running turn owned by the requested task in this session.
    ///
    /// Returns a typed error without changing any task, turn, lifecycle history, or existing
    /// outcome when the task or turn cannot be completed.
    pub fn complete_turn(
        &mut self,
        task_id: Uuid,
        turn_id: Uuid,
        outcome: TurnOutcome,
    ) -> Result<(), TurnCompletionError> {
        self.complete_turn_with_activity(task_id, turn_id, outcome, &[])
    }

    pub(crate) fn complete_turn_with_activity(
        &mut self,
        task_id: Uuid,
        turn_id: Uuid,
        outcome: TurnOutcome,
        activity: &[TurnActivitySummary],
    ) -> Result<(), TurnCompletionError> {
        let task = self
            .get_task(task_id)
            .ok_or(TurnCompletionError::TaskNotFound { task_id })?;
        if task.get_turn(turn_id).is_none() {
            let owner_task_id = self
                .tasks
                .iter()
                .find(|candidate| candidate.get_turn(turn_id).is_some())
                .map(Task::id);
            return match owner_task_id {
                Some(owner_task_id) => Err(TurnCompletionError::ForeignTurn {
                    task_id,
                    turn_id,
                    owner_task_id,
                }),
                None => Err(TurnCompletionError::TurnNotFound { task_id, turn_id }),
            };
        }

        self.get_task_mut(task_id)
            .ok_or(TurnCompletionError::TaskNotFound { task_id })?
            .complete_turn_with_activity(turn_id, outcome, activity)
    }

    /// Records metadata-only activity and cancels a running task-owned turn and its task.
    ///
    /// Activity summaries are appended in order before the existing lifecycle cancellation
    /// transitions. Cancellation does not create a success or failure outcome.
    pub fn cancel_turn_with_activity(
        &mut self,
        task_id: Uuid,
        turn_id: Uuid,
        activity: &[TurnActivitySummary],
    ) -> Result<(), TurnCompletionError> {
        let Some(task_index) = self.tasks.iter().position(|task| task.id == task_id) else {
            return Err(TurnCompletionError::TaskNotFound { task_id });
        };

        let Some(turn_index) = self.tasks[task_index]
            .turns
            .iter()
            .position(|turn| turn.id == turn_id)
        else {
            let owner_task_id = self
                .tasks
                .iter()
                .find(|task| task.get_turn(turn_id).is_some())
                .map(Task::id);
            return match owner_task_id {
                Some(owner_task_id) => Err(TurnCompletionError::ForeignTurn {
                    task_id,
                    turn_id,
                    owner_task_id,
                }),
                None => Err(TurnCompletionError::TurnNotFound { task_id, turn_id }),
            };
        };

        let task = &self.tasks[task_index];
        let turn_state = task.turns[turn_index].state;
        if turn_state != TurnState::Running {
            return Err(TurnCompletionError::TurnNotRunning {
                turn_id,
                state: turn_state,
            });
        }
        if !task.state.can_transition_to(TaskState::Cancelled) {
            return Err(TurnCompletionError::TaskTransition(TransitionError {
                from: task.state,
                to: TaskState::Cancelled,
                blocking_turn: None,
            }));
        }

        let task = &mut self.tasks[task_index];
        if let Ok(snapshots) = self.permission_modes.lock() {
            if let Some(snapshot) = snapshots.get(&task_id) {
                snapshot.task_cancellation.store(true, Ordering::SeqCst);
                if let Some(cancellation) = snapshot.active_host_cancellation.as_ref() {
                    cancellation.store(true, Ordering::SeqCst);
                }
            }
        }
        task.record_activity(turn_index, activity);
        task.cancel().map_err(TurnCompletionError::TaskTransition)
    }

    fn running_workspace_task(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
    ) -> Result<&Task, WorkspaceReadError> {
        let task = self
            .get_task(task_id)
            .ok_or(WorkspaceReadError::TaskNotFound { task_id })?;
        let turn = match task.get_turn(turn_id) {
            Some(turn) => turn,
            None => {
                let owner_task_id = self
                    .tasks
                    .iter()
                    .find(|candidate| candidate.get_turn(turn_id).is_some())
                    .map(Task::id);
                return match owner_task_id {
                    Some(owner_task_id) => Err(WorkspaceReadError::ForeignTurn {
                        task_id,
                        turn_id,
                        owner_task_id,
                    }),
                    None => Err(WorkspaceReadError::TurnNotFound { task_id, turn_id }),
                };
            }
        };
        if turn.state() != TurnState::Running {
            return Err(WorkspaceReadError::TurnNotRunning {
                turn_id,
                state: turn.state(),
            });
        }
        Ok(task)
    }

    /// Checks task ownership and running-turn state without performing a workspace operation.
    pub(crate) fn validate_running_turn(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
    ) -> Result<(), WorkspaceReadError> {
        self.running_workspace_task(task_id, turn_id).map(|_| ())
    }

    /// Captures the current managed revision for an approved registered extension effect.
    pub(crate) fn extension_workspace_snapshot(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
    ) -> Result<(FileIdentity, u64), WorkspaceReadError> {
        let task = self.running_workspace_task(task_id, turn_id)?;
        let root = task
            .workspace_root
            .as_ref()
            .map_err(|error| WorkspaceReadError::File {
                message: error.message().to_owned(),
            })?;
        if !workspace_revision_fence_is_registered_for_root(&task.workspace_revision, root) {
            return Err(WorkspaceReadError::File {
                message: "workspace revision state is unavailable".into(),
            });
        }
        let (_read_lease, revision) =
            task.workspace_revision
                .begin_read()
                .map_err(|_| WorkspaceReadError::File {
                    message: "workspace revision state is unavailable".into(),
                })?;
        let identity = root.identity().map_err(|error| WorkspaceReadError::File {
            message: error.to_string(),
        })?;
        Ok((identity, revision))
    }

    /// Runs one effect only while the captured workspace identity and revision are still current.
    /// The read lease stays held for the full synchronous effect, excluding managed writers.
    pub(crate) fn with_extension_workspace_snapshot<T>(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
        expected_identity: FileIdentity,
        expected_revision: u64,
        effect: impl FnOnce() -> T,
    ) -> Result<Option<T>, WorkspaceReadError> {
        let task = self.running_workspace_task(task_id, turn_id)?;
        let root = task
            .workspace_root
            .as_ref()
            .map_err(|error| WorkspaceReadError::File {
                message: error.message().to_owned(),
            })?;
        if !workspace_revision_fence_is_registered_for_root(&task.workspace_revision, root) {
            return Err(WorkspaceReadError::File {
                message: "workspace revision state is unavailable".into(),
            });
        }
        let (_read_lease, current_revision) =
            task.workspace_revision
                .begin_read()
                .map_err(|_| WorkspaceReadError::File {
                    message: "workspace revision state is unavailable".into(),
                })?;
        let current_identity = root.identity().map_err(|error| WorkspaceReadError::File {
            message: error.to_string(),
        })?;
        if current_identity != expected_identity || current_revision != expected_revision {
            return Ok(None);
        }
        Ok(Some(effect()))
    }

    /// Grants this task the fixed offline Cargo profile for the TaskSession lifetime.
    /// Only trusted embedding code may grant it; model arguments and restored checkpoints
    /// never grant process authority. This preserves the original unbounded session grant.
    pub fn authorize_offline_cargo_tests(
        &self,
        task_id: Uuid,
        policy: crate::OfflineCargoPolicy,
    ) -> Result<(), &'static str> {
        self.install_process_grant(
            task_id,
            Arc::new(policy),
            ProcessGrantSpec {
                mode: GrantMode::Standing,
                scope: GrantScope::Session,
                exact_filter: None,
                expiry: None,
                read_only_exec: None,
                source_grant_id: None,
            },
        )
    }

    /// Grants a fixed-profile standing run for exactly one optional Cargo test filter.
    /// `None` means the no-filter operation. The grant expires after at most 24 hours.
    pub fn authorize_offline_cargo_tests_scoped(
        &self,
        task_id: Uuid,
        policy: crate::OfflineCargoPolicy,
        exact_filter: Option<&str>,
        lifetime: Duration,
    ) -> Result<(), &'static str> {
        let expiry = GrantExpiry::from_lifetime(lifetime)?;
        self.install_process_grant(
            task_id,
            Arc::new(policy),
            ProcessGrantSpec {
                mode: GrantMode::Standing,
                scope: GrantScope::ExactFilter,
                exact_filter: exact_filter.map(str::to_owned),
                expiry: Some(expiry),
                read_only_exec: None,
                source_grant_id: None,
            },
        )
    }

    /// Grants one exact fixed-profile operation. Approval is bound to the current workspace
    /// revision and expires after at most 24 hours; a workspace mutation invalidates it.
    pub fn authorize_offline_cargo_test_once(
        &self,
        task_id: Uuid,
        policy: crate::OfflineCargoPolicy,
        exact_filter: Option<&str>,
        lifetime: Duration,
    ) -> Result<(), &'static str> {
        let expiry = GrantExpiry::from_lifetime(lifetime)?;
        self.install_process_grant(
            task_id,
            Arc::new(policy),
            ProcessGrantSpec {
                mode: GrantMode::OneShot,
                scope: GrantScope::ExactFilter,
                exact_filter: exact_filter.map(str::to_owned),
                expiry: Some(expiry),
                read_only_exec: None,
                source_grant_id: None,
            },
        )
    }

    /// Grants one exact direct-argv request after the trusted host obtains approval.
    /// The grant is one-shot, bound to the current workspace revision, and expires within 24 hours.
    pub fn authorize_offline_read_only_exec_once(
        &self,
        task_id: Uuid,
        policy: crate::OfflineCargoPolicy,
        request: crate::tools::process::OfflineReadOnlyExecRequest,
        lifetime: Duration,
    ) -> Result<(), &'static str> {
        let expiry = GrantExpiry::from_lifetime(lifetime)?;
        self.install_process_grant(
            task_id,
            Arc::new(policy),
            ProcessGrantSpec {
                mode: GrantMode::OneShot,
                scope: GrantScope::ExactIntent,
                exact_filter: None,
                expiry: Some(expiry),
                read_only_exec: Some(request),
                source_grant_id: None,
            },
        )
    }

    /// Converts a current host-installed process policy into one exact direct-argv grant after
    /// approval. The source grant must remain current and nonexpired through the replacement.
    pub fn authorize_offline_read_only_exec_once_from_current_policy(
        &self,
        task_id: Uuid,
        request: crate::tools::process::OfflineReadOnlyExecRequest,
        lifetime: Duration,
    ) -> Result<(), &'static str> {
        let expiry = GrantExpiry::from_lifetime(lifetime)?;
        let grants = self
            .process_grants
            .lock()
            .map_err(|_| "process grant state is unavailable")?;
        let state = grants
            .get(&task_id)
            .cloned()
            .ok_or("trusted process policy is unavailable")?;
        drop(grants);
        let (policy, source_grant_id) = {
            let state = state
                .lock()
                .map_err(|_| "process grant state is unavailable")?;
            let grant = state
                .current
                .as_ref()
                .filter(|grant| {
                    grant.task_id == task_id
                        && !grant.expired()
                        && !grant.consumed
                        && !grant
                            .policy
                            .cancellation()
                            .load(std::sync::atomic::Ordering::SeqCst)
                })
                .ok_or("trusted process policy is unavailable")?;
            (grant.policy.fork_for_new_grant()?, grant.grant_id)
        };
        self.install_process_grant(
            task_id,
            Arc::new(policy),
            ProcessGrantSpec {
                mode: GrantMode::OneShot,
                scope: GrantScope::ExactIntent,
                exact_filter: None,
                expiry: Some(expiry),
                read_only_exec: Some(request),
                source_grant_id: Some(source_grant_id),
            },
        )
    }

    /// Revokes the active process grant and signals cancellation to its current policy.
    /// A replacement grant or a fresh authorization is required before another run.
    pub fn revoke_offline_cargo_tests(&self, task_id: Uuid) -> Result<(), &'static str> {
        if self.get_task(task_id).is_none() {
            return Err("task not found");
        }
        let grants = self
            .process_grants
            .lock()
            .map_err(|_| "process grant state is unavailable")?;
        let Some(state) = grants.get(&task_id) else {
            return Ok(());
        };
        let mut state = state
            .lock()
            .map_err(|_| "process grant state is unavailable")?;
        if let Some(grant) = state.current.take() {
            grant
                .policy
                .cancellation()
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        state.next_epoch()?;
        Ok(())
    }

    fn install_process_grant(
        &self,
        task_id: Uuid,
        policy: Arc<crate::OfflineCargoPolicy>,
        spec: ProcessGrantSpec,
    ) -> Result<(), &'static str> {
        let ProcessGrantSpec {
            mode,
            scope,
            exact_filter,
            expiry,
            read_only_exec,
            source_grant_id,
        } = spec;
        let task = self.get_task(task_id).ok_or("task not found")?;
        let root = task
            .workspace_root
            .as_ref()
            .map_err(|_| "task workspace is unavailable")?;
        if !workspace_revision_fence_is_registered_for_root(&task.workspace_revision, root) {
            return Err("workspace revision state is unavailable");
        }
        if matches!(scope, GrantScope::ExactFilter)
            && crate::tools::process::validate_test_filter(exact_filter.as_deref()).is_err()
        {
            return Err("test filter is invalid");
        }
        let scoped = matches!(scope, GrantScope::ExactFilter | GrantScope::ExactIntent);
        if expiry.is_some() != scoped
            || (scope == GrantScope::ExactIntent
                && (mode != GrantMode::OneShot
                    || exact_filter.is_some()
                    || read_only_exec.is_none()))
            || (scope != GrantScope::ExactIntent && read_only_exec.is_some())
        {
            return Err("grant scope and expiry are inconsistent");
        }
        if policy
            .cancellation()
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err("a cancelled process policy cannot be granted");
        }

        let state = {
            let mut grants = self
                .process_grants
                .lock()
                .map_err(|_| "process grant state is unavailable")?;
            grants
                .entry(task_id)
                .or_insert_with(|| Arc::new(Mutex::new(ProcessGrantState::default())))
                .clone()
        };
        let (next_epoch, grant_id) = {
            let mut state = state
                .lock()
                .map_err(|_| "process grant state is unavailable")?;
            if let Some(source_grant_id) = source_grant_id {
                let source_is_current = state.current.as_ref().is_some_and(|grant| {
                    grant.grant_id == source_grant_id
                        && !grant.expired()
                        && !grant.consumed
                        && !grant
                            .policy
                            .cancellation()
                            .load(std::sync::atomic::Ordering::SeqCst)
                });
                if !source_is_current {
                    return Err("trusted process policy changed while authorizing");
                }
            }
            (state.candidate_epoch()?, Uuid::new_v4())
        };
        let mut grant = ProcessGrant {
            task_id,
            grant_id,
            epoch: next_epoch,
            mode,
            scope,
            exact_filter,
            expiry,
            policy,
            read_only_exec,
            consumed: false,
            approved_digest: None,
        };

        let revision_guard = if mode == GrantMode::OneShot {
            let (revision_guard, revision) = task
                .workspace_revision
                .begin_read()
                .map_err(|_| "workspace revision state is unavailable")?;
            let root = task
                .workspace_root
                .as_ref()
                .map_err(|_| "task workspace is unavailable")?;
            let intent = process_intent(
                &grant,
                self.id,
                grant.exact_filter.as_deref(),
                root,
                revision,
            )?;
            grant.approved_digest = Some(intent.digest()?);
            Some(revision_guard)
        } else {
            None
        };

        let mut state = state
            .lock()
            .map_err(|_| "process grant state is unavailable")?;
        if let Some(source_grant_id) = source_grant_id {
            let source_is_current = state.current.as_ref().is_some_and(|source| {
                source.grant_id == source_grant_id
                    && !source.expired()
                    && !source.consumed
                    && !source
                        .policy
                        .cancellation()
                        .load(std::sync::atomic::Ordering::SeqCst)
            });
            if !source_is_current {
                return Err("trusted process policy changed while authorizing");
            }
        }
        state.replace_at_epoch(next_epoch, grant)?;
        drop(revision_guard);
        Ok(())
    }

    /// Executes the one fixed profile after task ownership and running-turn checks.
    pub fn run_offline_cargo_tests(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
        test_filter: Option<&str>,
    ) -> Result<crate::ProcessResult, WorkspaceReadError> {
        let task = self.running_workspace_task(task_id, turn_id)?;
        if crate::tools::process::validate_test_filter(test_filter).is_err() {
            return Ok(crate::ProcessResult::invalid_test_filter());
        }
        let state = self
            .process_grants
            .lock()
            .ok()
            .and_then(|grants| grants.get(&task_id).cloned());
        let Some(state) = state else {
            return Ok(crate::ProcessResult::denied(test_filter));
        };
        let grant = state.lock().ok().and_then(|state| {
            state
                .current
                .as_ref()
                .filter(|grant| grant.epoch == state.epoch)
                .cloned()
        });
        let Some(grant) = grant else {
            return Ok(crate::ProcessResult::denied(test_filter));
        };
        if grant.task_id != task_id
            || grant.read_only_exec.is_some()
            || !grant.allows_filter(test_filter)
            || grant.expired()
            || grant.consumed
            || grant.epoch == 0
        {
            return Ok(crate::ProcessResult::denied(test_filter));
        }
        let root = task
            .workspace_root
            .as_ref()
            .map_err(|error| WorkspaceReadError::File {
                message: error.message().to_owned(),
            })?;
        if !workspace_revision_fence_is_registered_for_root(&task.workspace_revision, root) {
            return Ok(crate::ProcessResult::denied(test_filter));
        }
        let (revision_guard, revision) =
            task.workspace_revision
                .begin_read()
                .map_err(|_| WorkspaceReadError::File {
                    message: "workspace revision state is unavailable".into(),
                })?;
        let _revision_guard = revision_guard;
        let intent = process_intent(&grant, self.id, test_filter, root, revision);
        let Ok(intent) = intent else {
            return Ok(crate::ProcessResult::denied(test_filter));
        };
        let Ok(expected_digest) = intent.digest() else {
            return Ok(crate::ProcessResult::denied(test_filter));
        };
        if grant.mode == GrantMode::OneShot && grant.approved_digest != Some(expected_digest) {
            return Ok(crate::ProcessResult::denied(test_filter));
        }
        #[cfg(test)]
        if self.test_process_results.borrow().contains_key(&task_id) {
            let authorized = state.lock().ok().is_some_and(|mut state| {
                matches!(
                    start_if_authorized(
                        &mut state,
                        &grant,
                        expected_digest,
                        Some(expected_digest),
                        || Ok::<(), ()>(()),
                    ),
                    Ok(())
                )
            });
            if !authorized {
                return Ok(crate::ProcessResult::denied_read_only_exec());
            }
            let mut process_results = self.test_process_results.borrow_mut();
            let Some(results) = process_results.get_mut(&task_id) else {
                return Ok(crate::ProcessResult::denied_read_only_exec());
            };
            self.test_process_filters
                .borrow_mut()
                .entry(task_id)
                .or_default()
                .push(test_filter.map(str::to_owned));
            return Ok(results
                .pop_front()
                .unwrap_or_else(|| crate::ProcessResult::denied(test_filter)));
        }
        let policy = Arc::clone(&grant.policy);
        let spawn_gate = process_spawn_gate(ProcessSpawnGateContext {
            state,
            expected: grant,
            expected_intent: intent,
            expected_digest,
            revision: Arc::clone(&task.workspace_revision),
            root: Arc::clone(root),
            session_id: self.id,
            test_filter: test_filter.map(str::to_owned),
        });
        Ok(crate::tools::process::run(
            root,
            &policy,
            test_filter,
            spawn_gate,
        ))
    }

    /// Executes one exactly approved direct-argv request through the existing process grant.
    pub fn run_offline_read_only_exec(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
        request: &crate::tools::process::OfflineReadOnlyExecRequest,
    ) -> Result<crate::ProcessResult, WorkspaceReadError> {
        let task = self.running_workspace_task(task_id, turn_id)?;
        let state = self
            .process_grants
            .lock()
            .ok()
            .and_then(|grants| grants.get(&task_id).cloned());
        let Some(state) = state else {
            return Ok(crate::ProcessResult::denied_read_only_exec_for_network(
                request.network(),
            ));
        };
        let grant = state.lock().ok().and_then(|state| {
            state
                .current
                .as_ref()
                .filter(|grant| grant.epoch == state.epoch)
                .cloned()
        });
        let Some(grant) = grant else {
            return Ok(crate::ProcessResult::denied_read_only_exec_for_network(
                request.network(),
            ));
        };
        if grant.task_id != task_id
            || grant.scope != GrantScope::ExactIntent
            || grant.read_only_exec.as_ref() != Some(request)
            || grant.exact_filter.is_some()
            || grant.expired()
            || grant.consumed
            || grant.epoch == 0
        {
            return Ok(crate::ProcessResult::denied_read_only_exec_for_network(
                request.network(),
            ));
        }
        let root = task
            .workspace_root
            .as_ref()
            .map_err(|error| WorkspaceReadError::File {
                message: error.message().to_owned(),
            })?;
        if !workspace_revision_fence_is_registered_for_root(&task.workspace_revision, root) {
            return Ok(crate::ProcessResult::denied_read_only_exec_for_network(
                request.network(),
            ));
        }
        let (revision_guard, revision) =
            task.workspace_revision
                .begin_read()
                .map_err(|_| WorkspaceReadError::File {
                    message: "workspace revision state is unavailable".into(),
                })?;
        let _revision_guard = revision_guard;
        let intent = process_intent(&grant, self.id, None, root, revision);
        let Ok(intent) = intent else {
            return Ok(crate::ProcessResult::denied_read_only_exec_for_network(
                request.network(),
            ));
        };
        let Ok(expected_digest) = intent.digest() else {
            return Ok(crate::ProcessResult::denied_read_only_exec_for_network(
                request.network(),
            ));
        };
        if grant.approved_digest != Some(expected_digest) {
            return Ok(crate::ProcessResult::denied_read_only_exec_for_network(
                request.network(),
            ));
        }
        #[cfg(test)]
        if self.test_process_results.borrow().contains_key(&task_id) {
            let authorized = state.lock().ok().is_some_and(|mut state| {
                matches!(
                    start_if_authorized(
                        &mut state,
                        &grant,
                        expected_digest,
                        Some(expected_digest),
                        || Ok::<(), ()>(()),
                    ),
                    Ok(())
                )
            });
            if !authorized {
                return Ok(crate::ProcessResult::denied_read_only_exec_for_network(
                    request.network(),
                ));
            }
            let mut process_results = self.test_process_results.borrow_mut();
            let Some(results) = process_results.get_mut(&task_id) else {
                return Ok(crate::ProcessResult::denied_read_only_exec_for_network(
                    request.network(),
                ));
            };
            self.test_process_filters
                .borrow_mut()
                .entry(task_id)
                .or_default()
                .push(None);
            let mut result = results.pop_front().unwrap_or_else(|| {
                crate::ProcessResult::denied_read_only_exec_for_network(request.network())
            });
            result.profile = crate::contracts::process_execution::read_only_profile_for_network(
                request.network(),
            );
            return Ok(result);
        }
        let spawn_gate = process_spawn_gate(ProcessSpawnGateContext {
            state,
            expected: grant.clone(),
            expected_intent: intent,
            expected_digest,
            revision: Arc::clone(&task.workspace_revision),
            root: Arc::clone(root),
            session_id: self.id,
            test_filter: None,
        });
        Ok(crate::tools::process::run_read_only_exec(
            root,
            &grant.policy,
            request,
            spawn_gate,
        ))
    }

    /// Runs one direct-argv host process under the task's explicitly confirmed Full Access mode.
    /// The task permission snapshot is checked before the runner and again at the spawn boundary.
    pub fn run_full_access_host_process(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
        request: &crate::tools::process::HostProcessRequest,
    ) -> Result<crate::ProcessResult, WorkspaceReadError> {
        self.running_workspace_task(task_id, turn_id)?;
        let (generation, cancellation) = {
            let Ok(mut snapshots) = self.permission_modes.lock() else {
                return Ok(crate::ProcessResult::denied_host_process());
            };
            let Some(snapshot) = snapshots.get_mut(&task_id) else {
                return Ok(crate::ProcessResult::denied_host_process());
            };
            if snapshot.host_process_recovery_hold {
                return Ok(crate::ProcessResult::host_process_recovery_hold());
            }
            if !full_access_host_start_available(snapshot) {
                return Ok(crate::ProcessResult::denied_host_process());
            }
            let cancellation = Arc::clone(&snapshot.task_cancellation);
            snapshot.active_host_cancellation = Some(Arc::clone(&cancellation));
            (snapshot.generation, cancellation)
        };

        let spawn_gate = full_access_host_spawn_gate(
            Arc::clone(&self.permission_modes),
            task_id,
            generation,
            Arc::clone(&cancellation),
        );

        let result =
            crate::tools::process::run_host_process(request, Arc::clone(&cancellation), spawn_gate);
        if let Ok(mut snapshots) = self.permission_modes.lock() {
            if let Some(snapshot) = snapshots.get_mut(&task_id) {
                if snapshot
                    .active_host_cancellation
                    .as_ref()
                    .is_some_and(|active| Arc::ptr_eq(active, &cancellation))
                {
                    snapshot.active_host_cancellation = None;
                }
                if result.recovery_hold {
                    snapshot.host_process_recovery_hold = true;
                }
            }
        }
        Ok(result)
    }

    #[cfg(test)]
    pub(crate) fn queue_offline_cargo_results_for_test(
        &mut self,
        task_id: Uuid,
        results: impl IntoIterator<Item = crate::ProcessResult>,
    ) {
        self.test_process_results
            .borrow_mut()
            .insert(task_id, results.into_iter().collect());
    }

    #[cfg(test)]
    pub(crate) fn offline_cargo_filters_for_test(&self, task_id: Uuid) -> Vec<Option<String>> {
        self.test_process_filters
            .borrow()
            .get(&task_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Reads one UTF-8 file for a currently running turn owned by this session.
    ///
    /// The relative path is resolved from this task's creation directory and follows the same
    /// workspace boundary, symlink, regular-file, and 1 MiB policies as the `show` command.
    /// This operation borrows the session immutably and does not change lifecycle state or history.
    pub fn read_workspace_file(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
        path: &Path,
    ) -> Result<String, WorkspaceReadError> {
        let task = self.running_workspace_task(task_id, turn_id)?;
        let root = task
            .workspace_root
            .as_ref()
            .map_err(|error| WorkspaceReadError::File {
                message: format!("task workspace could not be resolved: {}", error.message()),
            })?;
        read_text_file_at(root, path.as_os_str()).map_err(|error| WorkspaceReadError::File {
            message: error.message().to_owned(),
        })
    }

    /// Lists immediate filesystem-native entry names for a currently running owned turn.
    ///
    /// The relative path is resolved from this task's creation directory and follows the same
    /// workspace boundary, symlink, missing-path, and directory policies as the `list` command.
    /// Names use the same deterministic order as `list` and can be used directly as path
    /// components. At most 1,024 immediate names are returned; larger directories fail without a
    /// partial result. This operation borrows the session immutably and does not change lifecycle
    /// state or history.
    pub fn list_workspace_directory(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
        path: &Path,
    ) -> Result<Vec<OsString>, WorkspaceListError> {
        let task = self
            .running_workspace_task(task_id, turn_id)
            .map_err(WorkspaceListError::from)?;
        let root = task
            .workspace_root
            .as_ref()
            .map_err(|error| WorkspaceListError::Directory {
                message: format!("task workspace could not be resolved: {}", error.message()),
            })?;
        list_task_directory_names_at(root, path.as_os_str()).map_err(|error| {
            WorkspaceListError::Directory {
                message: error.message().to_owned(),
            }
        })
    }

    /// Searches immediate regular UTF-8 files in one workspace directory for a literal query.
    ///
    /// Paths are relative to the task's captured workspace. Entry symlinks and non-regular files
    /// are skipped; directory traversal is not recursive. Queries, total bytes scanned, and
    /// returned file-line locations are bounded to 4 KiB, 16 MiB, and 10,000 locations. Each
    /// file remains limited to 1 MiB, and directories use the existing 1,024-entry limit. Query
    /// and file contents are not retained in task activity history.
    pub fn search_workspace_text(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
        directory: &Path,
        query: &str,
    ) -> Result<Vec<WorkspaceSearchLocation>, WorkspaceSearchError> {
        let task = self
            .running_workspace_task(task_id, turn_id)
            .map_err(WorkspaceSearchError::from)?;
        let root = task
            .workspace_root
            .as_ref()
            .map_err(|error| WorkspaceSearchError::Search {
                message: format!("task workspace could not be resolved: {}", error.message()),
            })?;
        search_text_files_at(root, directory.as_os_str(), query)
            .map(|matches| {
                matches
                    .into_iter()
                    .map(|(path, line)| WorkspaceSearchLocation { path, line })
                    .collect()
            })
            .map_err(|error| WorkspaceSearchError::Search {
                message: error.message().to_owned(),
            })
    }

    /// Creates exactly one directory for a currently running turn owned by this session.
    ///
    /// The relative path is resolved from this task's captured workspace. Its parent must already
    /// exist; symlink components, escaping paths, and existing targets are rejected. Creation uses
    /// the process umask and does not change lifecycle state or history.
    pub fn create_workspace_directory(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
        path: &Path,
    ) -> Result<(), WorkspaceCreateDirectoryError> {
        let task = self
            .running_workspace_task(task_id, turn_id)
            .map_err(WorkspaceCreateDirectoryError::from)?;
        let root = task.workspace_root.as_ref().map_err(|error| {
            WorkspaceCreateDirectoryError::Directory {
                message: format!("task workspace could not be resolved: {}", error.message()),
            }
        })?;
        let _mutation =
            begin_managed_workspace_mutation(&task.workspace_revision, root).map_err(|_| {
                WorkspaceCreateDirectoryError::Directory {
                    message: "workspace revision state is unavailable".into(),
                }
            })?;
        create_directory_at(root, path.as_os_str()).map_err(|error| {
            WorkspaceCreateDirectoryError::Directory {
                message: error.message().to_owned(),
            }
        })
    }

    /// Searches regular UTF-8 files recursively under one workspace directory for a literal query.
    ///
    /// Paths are relative to the task's captured workspace. Entry symlinks and non-regular files
    /// are skipped; hidden entries are included. Queries, files, cumulative bytes, locations,
    /// traversal depth, and directory entries are bounded to 4 KiB, 1 MiB, 16 MiB, 10,000,
    /// 16 levels, and 4,096 entries. Query and file contents are not retained in activity history.
    pub fn search_workspace_tree_text(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
        directory: &Path,
        query: &str,
    ) -> Result<Vec<WorkspaceSearchLocation>, WorkspaceSearchError> {
        let task = self
            .running_workspace_task(task_id, turn_id)
            .map_err(WorkspaceSearchError::from)?;
        let root = task
            .workspace_root
            .as_ref()
            .map_err(|error| WorkspaceSearchError::Search {
                message: format!("task workspace could not be resolved: {}", error.message()),
            })?;
        search_tree_text_files_at(root, directory.as_os_str(), query)
            .map(|matches| {
                matches
                    .into_iter()
                    .map(|(path, line)| WorkspaceSearchLocation { path, line })
                    .collect()
            })
            .map_err(|error| WorkspaceSearchError::Search {
                message: error.message().to_owned(),
            })
    }

    /// Creates one UTF-8 file for a currently running turn owned by this session.
    ///
    /// The relative path is resolved from this task's creation directory and follows the same
    /// workspace boundary, symlink, parent-directory, create-only, and 1 MiB policies as the
    /// `write` command. This operation borrows the session immutably and does not change lifecycle
    /// state or history.
    pub fn create_workspace_file(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
        path: &Path,
        text: &str,
    ) -> Result<(), WorkspaceWriteError> {
        let task = self
            .get_task(task_id)
            .ok_or(WorkspaceWriteError::TaskNotFound { task_id })?;
        let turn = match task.get_turn(turn_id) {
            Some(turn) => turn,
            None => {
                let owner_task_id = self
                    .tasks
                    .iter()
                    .find(|candidate| candidate.get_turn(turn_id).is_some())
                    .map(Task::id);
                return match owner_task_id {
                    Some(owner_task_id) => Err(WorkspaceWriteError::ForeignTurn {
                        task_id,
                        turn_id,
                        owner_task_id,
                    }),
                    None => Err(WorkspaceWriteError::TurnNotFound { task_id, turn_id }),
                };
            }
        };
        if turn.state() != TurnState::Running {
            return Err(WorkspaceWriteError::TurnNotRunning {
                turn_id,
                state: turn.state(),
            });
        }

        let root = task
            .workspace_root
            .as_ref()
            .map_err(|error| WorkspaceWriteError::File {
                message: format!("task workspace could not be resolved: {}", error.message()),
            })?;
        let _mutation =
            begin_managed_workspace_mutation(&task.workspace_revision, root).map_err(|_| {
                WorkspaceWriteError::File {
                    message: "workspace revision state is unavailable".into(),
                }
            })?;
        create_text_file_at(root, path.as_os_str(), text).map_err(|error| {
            WorkspaceWriteError::File {
                message: error.message().to_owned(),
            }
        })
    }

    /// Replaces one unique exact text match in an existing UTF-8 file for a running task turn.
    ///
    /// The path is resolved beneath the task's captured workspace. Symlink path components,
    /// non-regular files, missing parents, and content over 1 MiB are rejected. The replacement
    /// is staged beside the original and committed with an atomic rename; this operation does not
    /// change lifecycle state or retain either text value in task history. Returns the resulting
    /// file size in bytes.
    pub fn replace_workspace_text(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
        path: &Path,
        match_text: &str,
        replacement_text: &str,
    ) -> Result<usize, WorkspaceReplaceError> {
        self.replace_workspace_text_with_revision(
            task_id,
            turn_id,
            path,
            match_text,
            replacement_text,
            None,
        )
    }

    pub(crate) fn replace_workspace_text_with_revision(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
        path: &Path,
        match_text: &str,
        replacement_text: &str,
        expected_revision: Option<&str>,
    ) -> Result<usize, WorkspaceReplaceError> {
        let task = self
            .running_workspace_task(task_id, turn_id)
            .map_err(WorkspaceReplaceError::from)?;
        let root = task
            .workspace_root
            .as_ref()
            .map_err(|error| WorkspaceReplaceError::File {
                message: format!("task workspace could not be resolved: {}", error.message()),
            })?;
        let _mutation =
            begin_managed_workspace_mutation(&task.workspace_revision, root).map_err(|_| {
                WorkspaceReplaceError::File {
                    message: "workspace revision state is unavailable".into(),
                }
            })?;
        replace_text_file_at_with_revision(
            root,
            path.as_os_str(),
            match_text,
            replacement_text,
            expected_revision,
        )
        .map_err(|error| WorkspaceReplaceError::File {
            message: error.message().to_owned(),
        })
    }

    /// Applies one context-checked unified diff to an existing UTF-8 file in a running task.
    ///
    /// The patch is resolved beneath the task's captured workspace. It preserves the file's line
    /// endings and supported permission bits, and succeeds only after atomic replacement and
    /// exact readback verification.
    pub(crate) fn apply_workspace_patch_with_revision(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
        path: &Path,
        patch: &str,
        expected_revision: Option<&str>,
    ) -> Result<PatchEvidence, WorkspaceReplaceError> {
        let task = self
            .running_workspace_task(task_id, turn_id)
            .map_err(WorkspaceReplaceError::from)?;
        let root = task
            .workspace_root
            .as_ref()
            .map_err(|error| WorkspaceReplaceError::File {
                message: format!("task workspace could not be resolved: {}", error.message()),
            })?;
        let _mutation =
            begin_managed_workspace_mutation(&task.workspace_revision, root).map_err(|_| {
                WorkspaceReplaceError::File {
                    message: "workspace revision state is unavailable".into(),
                }
            })?;
        apply_patch_file_at_with_revision(root, path.as_os_str(), patch, expected_revision).map_err(
            |error| WorkspaceReplaceError::File {
                message: error.message().to_owned(),
            },
        )
    }

    /// Returns the tasks in creation order as a read-only slice.
    pub fn list_tasks(&self) -> &[Task] {
        &self.tasks
    }
}

fn process_intent(
    grant: &ProcessGrant,
    session_id: Uuid,
    test_filter: Option<&str>,
    root: &WorkspaceRoot,
    revision: u64,
) -> Result<ProcessIntent, &'static str> {
    let identity = root
        .identity()
        .map_err(|_| "workspace identity is unavailable")?;
    let facts = match grant.read_only_exec.as_ref() {
        Some(request) => grant
            .policy
            .authorization_facts_for_read_only_exec(request)?,
        None => grant.policy.authorization_facts()?,
    };
    Ok(ProcessIntent::for_grant(
        grant,
        session_id,
        test_filter,
        identity,
        revision,
        facts,
    ))
}

fn workspace_revision_fence_is_registered_for_root(
    revision: &Arc<WorkspaceRevisionFence>,
    root: &WorkspaceRoot,
) -> bool {
    let Ok(identity) = root.identity() else {
        return false;
    };
    WorkspaceRevisionFence::is_registered_for_identity(revision, identity)
}

fn begin_managed_workspace_mutation<'a>(
    revision: &'a Arc<WorkspaceRevisionFence>,
    root: &WorkspaceRoot,
) -> Result<RwLockWriteGuard<'a, ()>, ()> {
    if !workspace_revision_fence_is_registered_for_root(revision, root) {
        return Err(());
    }
    revision.begin_mutation()
}

struct ProcessSpawnGateContext {
    state: Arc<Mutex<ProcessGrantState>>,
    expected: ProcessGrant,
    expected_intent: ProcessIntent,
    expected_digest: [u8; 32],
    revision: Arc<WorkspaceRevisionFence>,
    root: Arc<WorkspaceRoot>,
    session_id: Uuid,
    test_filter: Option<String>,
}

fn process_spawn_gate(context: ProcessSpawnGateContext) -> SpawnAuthorizationGate {
    let ProcessSpawnGateContext {
        state,
        expected,
        expected_intent,
        expected_digest,
        revision,
        root,
        session_id,
        test_filter,
    } = context;
    Box::new(move |command, spawn_action| {
        if !workspace_revision_fence_is_registered_for_root(&revision, &root) {
            return Err(SpawnGateError::Denied);
        }
        let Ok(mut state) = state.lock() else {
            return Err(SpawnGateError::Denied);
        };
        if !launch_command_matches_intent(&command, &expected_intent) {
            return Err(SpawnGateError::Denied);
        }
        if state.epoch != expected.epoch
            || expected.grant_id != expected_intent.grant_id
            || expected.epoch != expected_intent.grant_epoch
            || expected.mode != expected_intent.mode
            || expected.scope != expected_intent.scope
            || expected.task_id != expected_intent.task_id
            || session_id != expected_intent.session_id
        {
            return Err(SpawnGateError::Denied);
        }
        let Some(active) = state.current.as_ref() else {
            return Err(SpawnGateError::Denied);
        };
        let active_scope_matches = if expected.read_only_exec.is_some() {
            active.scope == GrantScope::ExactIntent
                && active.read_only_exec == expected.read_only_exec
                && test_filter.is_none()
        } else {
            active.allows_filter(test_filter.as_deref())
        };
        if active.task_id != expected.task_id
            || active.grant_id != expected.grant_id
            || active.epoch != expected.epoch
            || active.mode != expected.mode
            || active.scope != expected.scope
            || active.exact_filter != expected.exact_filter
            || active.read_only_exec != expected.read_only_exec
            || active.expiry != expected.expiry
            || !active_scope_matches
            || active.expired()
            || !Arc::ptr_eq(&active.policy, &expected.policy)
        {
            return Err(SpawnGateError::Denied);
        }
        let current_intent = process_intent(
            active,
            session_id,
            test_filter.as_deref(),
            &root,
            revision.current_revision(),
        )
        .ok();
        let current_digest = current_intent.and_then(|intent| intent.digest().ok());
        if expected_intent.digest().ok() != Some(expected_digest) {
            return Err(SpawnGateError::Denied);
        }
        match start_if_authorized(
            &mut state,
            &expected,
            expected_digest,
            current_digest,
            || spawn_action(command),
        ) {
            Ok(child) => Ok(child),
            Err(ProcessStartError::Denied) => Err(SpawnGateError::Denied),
            Err(ProcessStartError::Spawn(error)) => Err(SpawnGateError::Spawn(error)),
        }
    })
}

fn full_access_host_spawn_gate(
    permission_modes: Arc<Mutex<std::collections::HashMap<Uuid, TaskPermissionSnapshot>>>,
    task_id: Uuid,
    generation: u64,
    cancellation: Arc<AtomicBool>,
) -> SpawnAuthorizationGate {
    Box::new(move |command, spawn_action| {
        let Ok(snapshots) = permission_modes.lock() else {
            return Err(SpawnGateError::Denied);
        };
        let authorized = snapshots.get(&task_id).is_some_and(|snapshot| {
            snapshot.generation == generation
                && snapshot.mode == crate::tools::permission_policy::PermissionMode::FullAccess
                && snapshot.full_access_confirmed
                && snapshot
                    .active_host_cancellation
                    .as_ref()
                    .is_some_and(|active| Arc::ptr_eq(active, &cancellation))
                && !cancellation.load(Ordering::SeqCst)
        });
        if !authorized {
            return Err(SpawnGateError::Denied);
        }
        // Keep the snapshot lock through spawn so a mode change cannot race between the
        // generation check and process creation. A later change signals the runner token.
        spawn_action(command).map_err(SpawnGateError::Spawn)
    })
}

fn full_access_host_start_available(snapshot: &TaskPermissionSnapshot) -> bool {
    snapshot.mode == crate::tools::permission_policy::PermissionMode::FullAccess
        && snapshot.full_access_confirmed
        && !snapshot.host_process_recovery_hold
        && snapshot.active_host_cancellation.is_none()
}

impl Default for TaskSession {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[path = "process_grant_tests.rs"]
mod process_grant_tests;

#[cfg(test)]
#[path = "full_access_host_authorization_tests.rs"]
mod full_access_host_authorization_tests;
