use crate::tools::{capture_workspace_root, CliError, FileIdentity, WorkspaceRoot};
use crate::ToolCallId;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(test)]
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak};
use uuid::Uuid;

/// The lifecycle states supported by a task.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Pending,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl TaskState {
    /// Returns the stable lowercase name used in lifecycle records.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub(super) fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::Pending, Self::Running | Self::Cancelled)
                | (
                    Self::Running,
                    Self::Succeeded | Self::Failed | Self::Cancelled
                )
        )
    }

    pub(super) fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }
}

impl fmt::Display for TaskState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// An attempted transition that is not valid for the task's current state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TransitionError {
    pub(super) from: TaskState,
    pub(super) to: TaskState,
    pub(super) blocking_turn: Option<(Uuid, TurnState)>,
}

impl TransitionError {
    /// Returns the task state before the rejected transition.
    pub fn from(self) -> TaskState {
        self.from
    }

    /// Returns the requested state of the rejected transition.
    pub fn to(self) -> TaskState {
        self.to
    }

    /// Returns the active turn that prevented a terminal task transition.
    pub fn blocking_turn(self) -> Option<(Uuid, TurnState)> {
        self.blocking_turn
    }
}

impl fmt::Display for TransitionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.blocking_turn {
            Some((turn_id, turn_state)) => write!(
                formatter,
                "cannot transition task from '{}' to '{}' while owned turn '{}' is '{}'",
                self.from.as_str(),
                self.to.as_str(),
                turn_id,
                turn_state.as_str()
            ),
            None => write!(
                formatter,
                "cannot transition task from '{}' to '{}'",
                self.from.as_str(),
                self.to.as_str()
            ),
        }
    }
}

impl std::error::Error for TransitionError {}

/// An attempt to create a turn for a terminal task.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TurnCreationError {
    task_state: TaskState,
}

impl TurnCreationError {
    /// Returns the terminal state that prevented turn creation.
    pub fn task_state(&self) -> TaskState {
        self.task_state
    }
}

impl fmt::Display for TurnCreationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "cannot create a turn for task in terminal state '{}'",
            self.task_state
        )
    }
}

impl std::error::Error for TurnCreationError {}

/// An immutable record of one successful state transition.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskEvent {
    pub(super) task_id: Uuid,
    pub(super) sequence: u64,
    pub(super) previous_state: TaskState,
    pub(super) new_state: TaskState,
}

impl TaskEvent {
    /// Returns the task whose history contains this event.
    pub fn task_id(&self) -> Uuid {
        self.task_id
    }

    /// Returns the one-based position of this transition in the task history.
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    /// Returns the state before this transition.
    pub fn previous_state(&self) -> TaskState {
        self.previous_state
    }

    /// Returns the state after this transition.
    pub fn new_state(&self) -> TaskState {
        self.new_state
    }
}

/// The lifecycle states supported by a task turn.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnState {
    Pending,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl TurnState {
    /// Returns the stable lowercase name used in lifecycle records.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub(super) fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::Pending, Self::Running | Self::Cancelled)
                | (
                    Self::Running,
                    Self::Succeeded | Self::Failed | Self::Cancelled
                )
        )
    }
}

impl fmt::Display for TurnState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The caller-provided result or failure detail recorded when a turn completes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TurnOutcome {
    /// The turn completed successfully with its result.
    Success { result: String },
    /// The turn failed with its failure detail.
    Failure { detail: String },
}

impl TurnOutcome {
    fn terminal_state(&self) -> TurnState {
        match self {
            Self::Success { .. } => TurnState::Succeeded,
            Self::Failure { .. } => TurnState::Failed,
        }
    }
}

/// The action category recorded when a workspace action fails.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TurnActivityAction {
    /// The fixed offline Cargo profile failed.
    OfflineCargoTest,
    /// A bounded direct-argv offline/read-only process profile failed.
    OfflineReadOnlyExec,
    /// An offline process using a disposable workspace copy.
    OfflineBoundedWorkspaceExec,
    /// A direct host process requested under Full Access.
    FullAccessHostProcess,
    /// A workspace file read failed.
    ReadFile,
    /// A bounded workspace file range read failed.
    ReadRange,
    /// A workspace directory listing failed.
    ListDirectory,
    /// A workspace directory creation failed.
    CreateDirectory,
    /// A workspace file creation failed.
    CreateFile,
    /// A workspace text replacement failed.
    ReplaceText,
    /// A workspace text search failed.
    SearchText,
    /// A recursive workspace text search failed.
    SearchTreeText,
    /// The decision source selected an unsupported action.
    Unsupported,
}

/// A metadata-only summary of one action or stop event in a task-owned turn.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TurnActivitySummary {
    /// Process metadata only; raw output and workspace identity are not retained.
    ProcessFinished {
        succeeded: bool,
        output_bytes: usize,
    },
    /// Metadata needed to re-evaluate an offline test result after later turns or checkpoint restore.
    OfflineCargoTestFinished {
        /// SHA-256 identity of the selected test filter; `None` represents the full suite.
        filter_hash: Option<[u8; 32]>,
        /// Whether complete, non-empty passing evidence was produced.
        passed: bool,
        /// A determinate `NoTestsMatched` failure permits a later filter choice.
        retry_any_filter: bool,
    },
    /// Metadata for one bounded offline/read-only direct-argv process operation.
    OfflineReadOnlyExecFinished {
        succeeded: bool,
        output_bytes: usize,
    },
    /// A file was read; only its byte count is retained.
    FileRead { bytes_read: usize },
    /// A file range was read; only its range and excerpt byte count are retained.
    FileRangeRead {
        start_line: usize,
        end_line: usize,
        bytes_returned: usize,
    },
    /// A directory was created; the requested path is not retained here.
    DirectoryCreated,
    /// A file was created; only its byte count is retained.
    FileCreated { bytes_written: usize },
    /// Text was replaced; only the resulting file size is retained.
    TextReplaced { bytes_written: usize },
    /// A directory was listed; entry names are not retained.
    DirectoryListed { entry_count: usize },
    /// Text was searched; only matching location counts are retained.
    TextSearched { location_count: usize },
    /// Workspace text was searched recursively; only matching location counts are retained.
    TreeTextSearched { location_count: usize },
    /// The decision source explicitly completed the turn; its result is not retained here.
    Completed,
    /// A registered extension completed; its workspace effects are not known to the harness.
    ExtensionCompleted,
    /// The caller requested another turn for the same task.
    Continued,
    /// The loop exhausted its action budget.
    BudgetExhausted { actions: usize },
    /// The caller cancelled the task-owned turn.
    Cancelled,
    /// A workspace or unsupported action failed.
    ActionFailed { action: TurnActivityAction },
}

/// A bounded category shared by read-only activity consumers.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskActivityKind {
    ProcessFinished,
    OfflineCargoTestFinished,
    OfflineReadOnlyExecFinished,
    FileRead,
    FileRangeRead,
    DirectoryCreated,
    FileCreated,
    TextReplaced,
    DirectoryListed,
    TextSearched,
    TreeTextSearched,
    Completed,
    ExtensionCompleted,
    Continued,
    BudgetExhausted,
    Cancelled,
    ActionFailed,
}

impl TaskActivityKind {
    /// Returns the stable category name used by metadata-only consumers.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ProcessFinished => "process_finished",
            Self::OfflineCargoTestFinished => "offline_cargo_test_finished",
            Self::OfflineReadOnlyExecFinished => "offline_read_only_exec_finished",
            Self::FileRead => "file_read",
            Self::FileRangeRead => "file_range_read",
            Self::DirectoryCreated => "directory_created",
            Self::FileCreated => "file_created",
            Self::TextReplaced => "text_replaced",
            Self::DirectoryListed => "directory_listed",
            Self::TextSearched => "text_searched",
            Self::TreeTextSearched => "tree_text_searched",
            Self::Completed => "completed",
            Self::ExtensionCompleted => "extension_completed",
            Self::Continued => "continued",
            Self::BudgetExhausted => "budget_exhausted",
            Self::Cancelled => "cancelled",
            Self::ActionFailed => "action_failed",
        }
    }
}

impl TurnActivitySummary {
    /// Returns the bounded category without exposing the summary's values.
    pub fn kind(self) -> TaskActivityKind {
        match self {
            Self::ProcessFinished { .. } => TaskActivityKind::ProcessFinished,
            Self::OfflineCargoTestFinished { .. } => TaskActivityKind::OfflineCargoTestFinished,
            Self::OfflineReadOnlyExecFinished { .. } => {
                TaskActivityKind::OfflineReadOnlyExecFinished
            }
            Self::FileRead { .. } => TaskActivityKind::FileRead,
            Self::FileRangeRead { .. } => TaskActivityKind::FileRangeRead,
            Self::DirectoryCreated => TaskActivityKind::DirectoryCreated,
            Self::FileCreated { .. } => TaskActivityKind::FileCreated,
            Self::TextReplaced { .. } => TaskActivityKind::TextReplaced,
            Self::DirectoryListed { .. } => TaskActivityKind::DirectoryListed,
            Self::TextSearched { .. } => TaskActivityKind::TextSearched,
            Self::TreeTextSearched { .. } => TaskActivityKind::TreeTextSearched,
            Self::Completed => TaskActivityKind::Completed,
            Self::ExtensionCompleted => TaskActivityKind::ExtensionCompleted,
            Self::Continued => TaskActivityKind::Continued,
            Self::BudgetExhausted { .. } => TaskActivityKind::BudgetExhausted,
            Self::Cancelled => TaskActivityKind::Cancelled,
            Self::ActionFailed { .. } => TaskActivityKind::ActionFailed,
        }
    }
}

/// An attempted transition that is not valid for a turn's current state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TurnTransitionError {
    UnknownTurn {
        turn_id: Uuid,
    },
    /// Starting a pending turn requires its owning task to be running.
    TaskNotRunning {
        task_id: Uuid,
        task_state: TaskState,
        turn_id: Uuid,
        turn_state: TurnState,
    },
    InvalidTransition {
        from: TurnState,
        to: TurnState,
    },
}

impl fmt::Display for TurnTransitionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownTurn { turn_id } => {
                write!(formatter, "turn '{turn_id}' is not owned by this task")
            }
            Self::TaskNotRunning {
                task_id,
                task_state,
                turn_id,
                turn_state,
            } => write!(
                formatter,
                "cannot start turn '{turn_id}' in state '{turn_state}' while owning task '{task_id}' is '{task_state}'"
            ),
            Self::InvalidTransition { from, to } => write!(
                formatter,
                "cannot transition turn from '{}' to '{}'",
                from.as_str(),
                to.as_str()
            ),
        }
    }
}

impl std::error::Error for TurnTransitionError {}

/// An attempt to complete or cancel a turn whose task or active turn is invalid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TurnCompletionError {
    /// The task identifier is not present in the session.
    TaskNotFound { task_id: Uuid },
    /// The turn identifier is not present in the requested task.
    TurnNotFound { task_id: Uuid, turn_id: Uuid },
    /// The turn identifier belongs to a different task in this session.
    ForeignTurn {
        task_id: Uuid,
        turn_id: Uuid,
        owner_task_id: Uuid,
    },
    /// The turn exists but is not currently running.
    TurnNotRunning { turn_id: Uuid, state: TurnState },
    /// The owning task cannot transition to cancelled in its current state.
    TaskTransition(TransitionError),
}

impl fmt::Display for TurnCompletionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TaskNotFound { task_id } => {
                write!(formatter, "task '{task_id}' is not in this session")
            }
            Self::TurnNotFound { task_id, turn_id } => {
                write!(formatter, "turn '{turn_id}' is not in task '{task_id}'")
            }
            Self::ForeignTurn {
                task_id,
                turn_id,
                owner_task_id,
            } => write!(
                formatter,
                "turn '{turn_id}' belongs to task '{owner_task_id}', not requested task '{task_id}'"
            ),
            Self::TurnNotRunning { turn_id, state } => write!(
                formatter,
                "turn '{turn_id}' is '{}', not running",
                state.as_str()
            ),
            Self::TaskTransition(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for TurnCompletionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::TaskTransition(error) => Some(error),
            Self::TaskNotFound { .. }
            | Self::TurnNotFound { .. }
            | Self::ForeignTurn { .. }
            | Self::TurnNotRunning { .. } => None,
        }
    }
}

/// An immutable record of one successful turn state transition.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TurnEvent {
    pub(super) task_id: Uuid,
    pub(super) turn_id: Uuid,
    pub(super) sequence: u64,
    pub(super) previous_state: TurnState,
    pub(super) new_state: TurnState,
}

impl TurnEvent {
    /// Returns the task that owns the turn for this event.
    pub fn task_id(&self) -> Uuid {
        self.task_id
    }

    /// Returns the turn whose history contains this event.
    pub fn turn_id(&self) -> Uuid {
        self.turn_id
    }

    /// Returns the one-based position of this transition in the turn history.
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    /// Returns the state before this transition.
    pub fn previous_state(&self) -> TurnState {
        self.previous_state
    }

    /// Returns the state after this transition.
    pub fn new_state(&self) -> TurnState {
        self.new_state
    }
}

/// The lifecycle change recorded in a task's combined history.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TaskHistoryTransition {
    /// A task changed lifecycle state.
    Task {
        previous_state: TaskState,
        new_state: TaskState,
    },
    /// A task created a turn in its initial state.
    TurnCreated {
        turn_id: Uuid,
        initial_state: TurnState,
    },
    /// A task-owned turn changed lifecycle state.
    Turn {
        turn_id: Uuid,
        previous_state: TurnState,
        new_state: TurnState,
    },
}

/// An immutable record in a task's combined task and turn lifecycle history.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TaskHistoryEvent {
    pub(super) task_id: Uuid,
    pub(super) sequence: u64,
    pub(super) transition: TaskHistoryTransition,
}

impl TaskHistoryEvent {
    /// Returns the task whose history contains this event.
    pub fn task_id(&self) -> Uuid {
        self.task_id
    }

    /// Returns the one-based position of this entry in the combined task history.
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    /// Returns which task or turn lifecycle change this entry records.
    pub fn transition(&self) -> TaskHistoryTransition {
        self.transition
    }
}

/// Internal activity input that keeps provider correlation beside one summary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CorrelatedTurnActivity {
    pub(crate) summary: TurnActivitySummary,
    pub(crate) tool_call_id: Option<ToolCallId>,
}

impl From<TurnActivitySummary> for CorrelatedTurnActivity {
    fn from(summary: TurnActivitySummary) -> Self {
        Self {
            summary,
            tool_call_id: None,
        }
    }
}

/// An immutable metadata-only action summary in a task's activity history.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskActivityEvent {
    pub(super) task_id: Uuid,
    pub(super) turn_id: Uuid,
    pub(super) sequence: u64,
    pub(super) summary: TurnActivitySummary,
    pub(super) tool_call_id: Option<ToolCallId>,
}

impl TaskActivityEvent {
    /// Returns the task that owns the summarized turn.
    pub fn task_id(&self) -> Uuid {
        self.task_id
    }

    /// Returns the turn that produced this activity.
    pub fn turn_id(&self) -> Uuid {
        self.turn_id
    }

    /// Returns this entry's one-based position in the task activity history.
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    /// Returns the action or stop summary without workspace data or result text.
    pub fn summary(&self) -> TurnActivitySummary {
        self.summary
    }

    /// Returns the validated opaque provider call ID associated with this activity, if present.
    pub fn tool_call_id(&self) -> Option<&ToolCallId> {
        self.tool_call_id.as_ref()
    }
}

/// A task-owned turn with a stable identifier and append-only transition history.
#[derive(Debug)]
pub struct Turn {
    pub(super) id: Uuid,
    pub(super) task_id: Uuid,
    pub(super) state: TurnState,
    pub(super) outcome: Option<TurnOutcome>,
    pub(super) events: Vec<TurnEvent>,
    pub(super) activity_history: Vec<TurnActivitySummary>,
}

impl Turn {
    fn new(task_id: Uuid) -> Self {
        Self {
            id: Uuid::new_v4(),
            task_id,
            state: TurnState::Pending,
            outcome: None,
            events: Vec::new(),
            activity_history: Vec::new(),
        }
    }

    /// Returns the stable turn identifier.
    pub fn id(&self) -> Uuid {
        self.id
    }

    /// Returns the identifier of the task that owns this turn.
    pub fn task_id(&self) -> Uuid {
        self.task_id
    }

    /// Returns the current lifecycle state.
    pub fn state(&self) -> TurnState {
        self.state
    }

    /// Returns the recorded terminal outcome by a read-only reference.
    ///
    /// State-only transitions and cancellation do not create an outcome.
    ///
    /// ```compile_fail
    /// use krypper::task_lifecycle::TurnOutcome;
    ///
    /// fn replace(outcome: &TurnOutcome) {
    ///     *outcome = TurnOutcome::Success {
    ///         result: "changed".to_owned(),
    ///     };
    /// }
    /// ```
    pub fn outcome(&self) -> Option<&TurnOutcome> {
        self.outcome.as_ref()
    }

    /// Returns lifecycle history as a read-only slice.
    pub fn events(&self) -> &[TurnEvent] {
        &self.events
    }

    /// Returns metadata-only action summaries in execution order.
    pub fn activity_history(&self) -> &[TurnActivitySummary] {
        &self.activity_history
    }

    fn record_transition(&mut self, next: TurnState) {
        self.events.push(TurnEvent {
            task_id: self.task_id,
            turn_id: self.id,
            sequence: self.events.len() as u64 + 1,
            previous_state: self.state,
            new_state: next,
        });
        self.state = next;
    }

    fn cancel_if_active(&mut self) -> Option<TurnState> {
        if matches!(self.state, TurnState::Pending | TurnState::Running) {
            let previous_state = self.state;
            self.record_transition(TurnState::Cancelled);
            Some(previous_state)
        } else {
            None
        }
    }

    /// Records a valid transition and leaves the turn unchanged on rejection.
    fn transition(&mut self, next: TurnState) -> Result<(), TurnTransitionError> {
        if !self.state.can_transition_to(next) {
            return Err(TurnTransitionError::InvalidTransition {
                from: self.state,
                to: next,
            });
        }

        self.record_transition(next);
        Ok(())
    }
}

/// A task with a stable identifier and an append-only transition history.
#[derive(Debug)]
pub struct Task {
    pub(super) id: Uuid,
    pub(super) description: String,
    pub(super) workspace_root: Result<Arc<WorkspaceRoot>, CliError>,
    pub(super) workspace_revision: Arc<WorkspaceRevisionFence>,
    pub(super) state: TaskState,
    pub(super) events: Vec<TaskEvent>,
    pub(super) history: Vec<TaskHistoryEvent>,
    pub(super) activity_history: Vec<TaskActivityEvent>,
    pub(super) turns: Vec<Turn>,
}

/// Serializes Product-managed workspace mutations for one captured workspace identity against
/// process runs and tracks its revision across sessions in this process. It does not observe
/// direct host writes.
#[derive(Debug, Default)]
pub(super) struct WorkspaceRevisionFence {
    lock: RwLock<()>,
    revision: AtomicU64,
    #[cfg(test)]
    pending_mutations: AtomicU64,
    #[cfg(test)]
    read_attempt_hook: std::sync::Mutex<Option<Arc<ReadAttemptHook>>>,
}

type WorkspaceFenceRegistry = Mutex<HashMap<FileIdentity, Weak<WorkspaceRevisionFence>>>;

// Weak entries share fences by filesystem identity without retaining idle workspaces.
static WORKSPACE_REVISION_FENCES: OnceLock<WorkspaceFenceRegistry> = OnceLock::new();

#[cfg(test)]
#[derive(Debug)]
pub(super) struct ReadAttemptHook {
    arrived_sender: mpsc::SyncSender<()>,
    arrived_receiver: Mutex<mpsc::Receiver<()>>,
    proceed_sender: mpsc::SyncSender<()>,
    proceed_receiver: Mutex<mpsc::Receiver<()>>,
}

#[cfg(test)]
impl ReadAttemptHook {
    pub(super) fn wait_until_read_attempted(&self) -> Result<(), ()> {
        self.arrived_receiver
            .lock()
            .map_err(|_| ())?
            .recv_timeout(std::time::Duration::from_secs(5))
            .map_err(|_| ())
    }

    pub(super) fn allow_read(&self) {
        let _ = self.proceed_sender.send(());
    }

    fn pause_before_read(&self) -> Result<(), ()> {
        self.arrived_sender.send(()).map_err(|_| ())?;
        self.proceed_receiver
            .lock()
            .map_err(|_| ())?
            .recv_timeout(std::time::Duration::from_secs(5))
            .map_err(|_| ())
    }
}

impl WorkspaceRevisionFence {
    pub(super) fn for_identity(identity: FileIdentity) -> Arc<Self> {
        let fences = WORKSPACE_REVISION_FENCES.get_or_init(Default::default);
        let mut fences = fences
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        fences.retain(|_, fence| fence.strong_count() > 0);
        if let Some(fence) = fences.get(&identity).and_then(Weak::upgrade) {
            return fence;
        }
        let fence = Arc::new(Self::default());
        fences.insert(identity, Arc::downgrade(&fence));
        fence
    }

    pub(super) fn is_registered_for_identity(fence: &Arc<Self>, identity: FileIdentity) -> bool {
        WORKSPACE_REVISION_FENCES
            .get()
            .and_then(|fences| fences.lock().ok())
            .and_then(|fences| fences.get(&identity).and_then(Weak::upgrade))
            .is_some_and(|registered| Arc::ptr_eq(&registered, fence))
    }

    pub(super) fn begin_read(&self) -> Result<(RwLockReadGuard<'_, ()>, u64), ()> {
        #[cfg(test)]
        if let Some(hook) = self
            .read_attempt_hook
            .lock()
            .ok()
            .and_then(|mut hook| hook.take())
        {
            hook.pause_before_read()?;
        }
        let guard = self.lock.read().map_err(|_| ())?;
        let revision = self.revision.load(Ordering::Acquire);
        Ok((guard, revision))
    }

    pub(super) fn begin_mutation(&self) -> Result<RwLockWriteGuard<'_, ()>, ()> {
        #[cfg(test)]
        self.pending_mutations.fetch_add(1, Ordering::SeqCst);
        let result = self.lock.write();
        #[cfg(test)]
        self.pending_mutations.fetch_sub(1, Ordering::SeqCst);
        let guard = result.map_err(|_| ())?;
        let revision = self.revision.load(Ordering::Relaxed);
        let next = revision.checked_add(1).ok_or(())?;
        self.revision.store(next, Ordering::Release);
        Ok(guard)
    }

    #[cfg(test)]
    pub(super) fn pending_mutations(&self) -> u64 {
        self.pending_mutations.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(super) fn pause_next_read_for_test(&self) -> Arc<ReadAttemptHook> {
        let (arrived_sender, arrived_receiver) = mpsc::sync_channel(1);
        let (proceed_sender, proceed_receiver) = mpsc::sync_channel(1);
        let hook = Arc::new(ReadAttemptHook {
            arrived_sender,
            arrived_receiver: Mutex::new(arrived_receiver),
            proceed_sender,
            proceed_receiver: Mutex::new(proceed_receiver),
        });
        *self.read_attempt_hook.lock().unwrap() = Some(Arc::clone(&hook));
        hook
    }

    pub(super) fn current_revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }
}

impl Task {
    /// Creates a pending task and captures the current directory as its workspace.
    ///
    /// Workspace operations report an error if that directory cannot be resolved.
    pub fn new(description: impl Into<String>) -> Self {
        let workspace_root = capture_workspace_root().map(Arc::new);
        let workspace_revision = match &workspace_root {
            Ok(root) => root
                .identity()
                .map(WorkspaceRevisionFence::for_identity)
                .unwrap_or_else(|_| Arc::new(WorkspaceRevisionFence::default())),
            Err(_) => Arc::new(WorkspaceRevisionFence::default()),
        };
        Self::new_with_workspace_root(description, workspace_root, workspace_revision)
    }

    pub(super) fn new_with_workspace_root(
        description: impl Into<String>,
        workspace_root: Result<Arc<WorkspaceRoot>, CliError>,
        workspace_revision: Arc<WorkspaceRevisionFence>,
    ) -> Self {
        Self {
            id: Uuid::new_v4(),
            description: description.into(),
            workspace_root,
            workspace_revision,
            state: TaskState::Pending,
            events: Vec::new(),
            history: Vec::new(),
            activity_history: Vec::new(),
            turns: Vec::new(),
        }
    }

    /// Returns the stable task identifier.
    pub fn id(&self) -> Uuid {
        self.id
    }

    /// Returns the task description.
    pub fn description(&self) -> &str {
        &self.description
    }

    /// Returns the current lifecycle state.
    pub fn state(&self) -> TaskState {
        self.state
    }

    /// Returns lifecycle history as a read-only slice.
    pub fn events(&self) -> &[TaskEvent] {
        &self.events
    }

    /// Returns task transitions, turn creations, and owned-turn transitions in chronological order.
    ///
    /// The returned slice is read-only; callers can mutate a copy without changing
    /// the task's recorded history.
    ///
    /// ```compile_fail
    /// use krypper::task_lifecycle::Task;
    /// let task = Task::new("A task");
    /// task.history().clear();
    /// ```
    pub fn history(&self) -> &[TaskHistoryEvent] {
        &self.history
    }

    /// Returns action summaries across owned turns in chronological order.
    pub fn activity_history(&self) -> &[TaskActivityEvent] {
        &self.activity_history
    }

    /// Current (lifecycle, activity) positions; the two logs are independent.
    pub(crate) fn history_high_water_marks(&self) -> (u64, u64) {
        (
            self.history.last().map_or(0, TaskHistoryEvent::sequence),
            self.activity_history
                .last()
                .map_or(0, TaskActivityEvent::sequence),
        )
    }

    fn record_transition(&mut self, next: TaskState) {
        let previous_state = self.state;
        self.events.push(TaskEvent {
            task_id: self.id,
            sequence: self.events.len() as u64 + 1,
            previous_state,
            new_state: next,
        });
        self.history.push(TaskHistoryEvent {
            task_id: self.id,
            sequence: self.history.len() as u64 + 1,
            transition: TaskHistoryTransition::Task {
                previous_state,
                new_state: next,
            },
        });
        self.state = next;
    }

    fn record_turn_history(
        history: &mut Vec<TaskHistoryEvent>,
        task_id: Uuid,
        turn_id: Uuid,
        previous_state: TurnState,
        new_state: TurnState,
    ) {
        history.push(TaskHistoryEvent {
            task_id,
            sequence: history.len() as u64 + 1,
            transition: TaskHistoryTransition::Turn {
                turn_id,
                previous_state,
                new_state,
            },
        });
    }

    /// Creates a pending turn, appending it to the turns and combined history in creation order.
    ///
    /// Returns an error without changing the task when it is terminal.
    pub fn create_turn(&mut self) -> Result<Uuid, TurnCreationError> {
        if self.state.is_terminal() {
            return Err(TurnCreationError {
                task_state: self.state,
            });
        }

        let turn = Turn::new(self.id);
        let turn_id = turn.id();
        let initial_state = turn.state();
        self.turns.push(turn);
        self.history.push(TaskHistoryEvent {
            task_id: self.id,
            sequence: self.history.len() as u64 + 1,
            transition: TaskHistoryTransition::TurnCreated {
                turn_id,
                initial_state,
            },
        });
        Ok(turn_id)
    }

    /// Returns a turn owned by this task by identifier.
    pub fn get_turn(&self, turn_id: Uuid) -> Option<&Turn> {
        self.turns.iter().find(|turn| turn.id == turn_id)
    }

    /// Records a valid transition for a turn owned by this task.
    pub fn transition_turn(
        &mut self,
        turn_id: Uuid,
        next: TurnState,
    ) -> Result<(), TurnTransitionError> {
        let task_id = self.id;
        let task_state = self.state;
        let previous_state = {
            let turn = self
                .turns
                .iter_mut()
                .find(|turn| turn.id == turn_id)
                .ok_or(TurnTransitionError::UnknownTurn { turn_id })?;
            if turn.state == TurnState::Pending
                && next == TurnState::Running
                && task_state != TaskState::Running
            {
                return Err(TurnTransitionError::TaskNotRunning {
                    task_id,
                    task_state,
                    turn_id,
                    turn_state: turn.state,
                });
            }
            let previous_state = turn.state;
            turn.transition(next)?;
            previous_state
        };
        Self::record_turn_history(&mut self.history, self.id, turn_id, previous_state, next);
        Ok(())
    }

    /// Completes a running turn and records its caller-provided outcome.
    ///
    /// The matching succeeded or failed state and lifecycle history entry are recorded with the
    /// outcome. A missing or non-running turn is left unchanged.
    pub fn complete_turn(
        &mut self,
        turn_id: Uuid,
        outcome: TurnOutcome,
    ) -> Result<(), TurnCompletionError> {
        self.complete_turn_with_correlated_activity(turn_id, outcome, &[])
    }

    pub(super) fn complete_turn_with_correlated_activity(
        &mut self,
        turn_id: Uuid,
        outcome: TurnOutcome,
        activity: &[CorrelatedTurnActivity],
    ) -> Result<(), TurnCompletionError> {
        let turn_index = self
            .turns
            .iter()
            .position(|turn| turn.id == turn_id)
            .ok_or(TurnCompletionError::TurnNotFound {
                task_id: self.id,
                turn_id,
            })?;
        let turn_state = self.turns[turn_index].state;
        if turn_state != TurnState::Running {
            return Err(TurnCompletionError::TurnNotRunning {
                turn_id,
                state: turn_state,
            });
        }

        let terminal_state = outcome.terminal_state();
        self.history.reserve(1);
        self.turns[turn_index].events.reserve(1);
        self.record_activity(turn_index, activity);
        self.turns[turn_index].outcome = Some(outcome);
        self.turns[turn_index].record_transition(terminal_state);
        Self::record_turn_history(
            &mut self.history,
            self.id,
            turn_id,
            TurnState::Running,
            terminal_state,
        );
        Ok(())
    }

    pub(super) fn record_activity(
        &mut self,
        turn_index: usize,
        activity: &[CorrelatedTurnActivity],
    ) {
        self.activity_history.reserve(activity.len());
        self.turns[turn_index]
            .activity_history
            .reserve(activity.len());
        let turn_id = self.turns[turn_index].id;
        for activity in activity {
            self.turns[turn_index]
                .activity_history
                .push(activity.summary);
            self.activity_history.push(TaskActivityEvent {
                task_id: self.id,
                turn_id,
                sequence: self.activity_history.len() as u64 + 1,
                summary: activity.summary,
                tool_call_id: activity.tool_call_id.clone(),
            });
        }
    }

    /// Returns turns in creation order as a read-only slice.
    pub fn turns(&self) -> &[Turn] {
        &self.turns
    }

    /// Cancels this pending or running task and each of its active turns.
    ///
    /// Active turns are cancelled in creation order before the task transition
    /// is recorded. Terminal turns are left unchanged. A task that is already
    /// terminal returns a transition error without changing any history.
    pub fn cancel(&mut self) -> Result<(), TransitionError> {
        if !self.state.can_transition_to(TaskState::Cancelled) {
            return Err(TransitionError {
                from: self.state,
                to: TaskState::Cancelled,
                blocking_turn: None,
            });
        }

        for turn in &mut self.turns {
            if let Some(previous_state) = turn.cancel_if_active() {
                Self::record_turn_history(
                    &mut self.history,
                    self.id,
                    turn.id,
                    previous_state,
                    TurnState::Cancelled,
                );
            }
        }

        self.record_transition(TaskState::Cancelled);
        Ok(())
    }

    /// Records a valid transition and leaves the task unchanged on rejection.
    pub fn transition(&mut self, next: TaskState) -> Result<(), TransitionError> {
        if !self.state.can_transition_to(next) {
            return Err(TransitionError {
                from: self.state,
                to: next,
                blocking_turn: None,
            });
        }

        if next.is_terminal() {
            if let Some(turn) = self
                .turns
                .iter()
                .find(|turn| matches!(turn.state, TurnState::Pending | TurnState::Running))
            {
                return Err(TransitionError {
                    from: self.state,
                    to: next,
                    blocking_turn: Some((turn.id, turn.state)),
                });
            }
        }

        self.record_transition(next);
        Ok(())
    }
}
