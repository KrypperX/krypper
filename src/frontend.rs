//! Renderer-neutral, in-process frontend contract.
//!
//! Negotiation describes what a frontend can consume. It does not authenticate
//! an actor, grant access to a task, or create an approval or execution route.

pub mod provider_directory;

use crate::streaming::{
    history_cursor_at_validated_positions, prepare_live_task_history_page, project_task_outcome,
    LiveTaskHistoryPage, StreamEvent, TaskHistoryCursor, TaskHistoryReadError,
};
use crate::task_lifecycle::{TaskSession, TaskState, TurnSnapshot, TurnState};
use std::{error::Error, fmt};
use uuid::Uuid;

/// Version of this frontend contract, independent of event envelope versions.
pub const FRONTEND_PROTOCOL_VERSION: u16 = 1;

/// Capability for bounded, metadata-only TaskSession history pages.
pub const TASK_HISTORY_CAPABILITY: &str = "krypper.task-history.v1";

/// Capability for a metadata-only point-in-time task snapshot.
pub const TASK_SNAPSHOT_CAPABILITY: &str = "krypper.task-snapshot.v1";

/// Capability for metadata-only terminal task outcomes, not saved pauses.
pub const TASK_TERMINAL_OUTCOME_CAPABILITY: &str = "krypper.task-terminal-outcome.v1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FrontendInitError {
    UnsupportedVersion,
    UnsupportedRequiredCapability,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FrontendHistoryError {
    CapabilityNotNegotiated,
    History(TaskHistoryReadError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FrontendSnapshotError {
    CapabilityNotNegotiated,
    TaskNotFound,
}

/// Rejections from reading a task invocation's terminal event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FrontendTerminalOutcomeError {
    CapabilityNotNegotiated,
    TaskOrTurnNotFound,
}

impl fmt::Display for FrontendTerminalOutcomeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::CapabilityNotNegotiated => {
                "frontend terminal outcome capability was not negotiated"
            }
            Self::TaskOrTurnNotFound => "task or turn does not exist in this session",
        })
    }
}

impl Error for FrontendTerminalOutcomeError {}

/// Rejections from inspecting a saved task, without checkpoint contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FrontendSavedTaskError {
    CapabilityNotNegotiated,
    InvalidCheckpoint,
    ExpectedSingleTask,
}

impl fmt::Display for FrontendSavedTaskError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::CapabilityNotNegotiated => "frontend task snapshot capability was not negotiated",
            Self::InvalidCheckpoint => {
                "saved task checkpoint could not be validated in this workspace"
            }
            Self::ExpectedSingleTask => "saved checkpoint must contain exactly one task",
        })
    }
}

impl Error for FrontendSavedTaskError {}

impl fmt::Display for FrontendInitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::UnsupportedVersion => "unsupported frontend protocol version",
            Self::UnsupportedRequiredCapability => "unsupported required frontend capability",
        })
    }
}

impl Error for FrontendInitError {}

impl fmt::Display for FrontendHistoryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CapabilityNotNegotiated => {
                formatter.write_str("frontend task history capability was not negotiated")
            }
            Self::History(cause) => write!(formatter, "frontend task history: {cause}"),
        }
    }
}

impl Error for FrontendHistoryError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::CapabilityNotNegotiated => None,
            Self::History(cause) => Some(cause),
        }
    }
}

impl fmt::Display for FrontendSnapshotError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::CapabilityNotNegotiated => "frontend task snapshot capability was not negotiated",
            Self::TaskNotFound => "task does not exist in this session",
        })
    }
}

impl Error for FrontendSnapshotError {}

/// A compact view of current task state, without task content or permissions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct FrontendTaskSnapshot {
    pub session_id: Uuid,
    pub task_id: Uuid,
    pub state: TaskState,
    /// Most recently created turn and its current state, when one exists.
    /// This may be pending or terminal and does not authorize commands or
    /// identify every active turn.
    pub latest_turn: Option<TurnSnapshot>,
    /// Count of turns in the pending lifecycle state at this snapshot.
    pub pending_turn_count: usize,
    /// Count of turns in the running lifecycle state, not proof of a live
    /// worker, active provider request, or permission to issue a command.
    pub running_turn_count: usize,
    /// End of both logs at the time of the snapshot. Use only to start a
    /// fresh, current-state view; this is not an acknowledgement of records
    /// the frontend has not read. Older history still needs a separate read.
    pub history_baseline: TaskHistoryCursor,
}

/// Identity and recorded state in a validated, single-task checkpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct FrontendSavedTask {
    pub session_id: Uuid,
    pub task_id: Uuid,
    /// Recorded lifecycle state, not a live worker or permission to resume.
    pub state: TaskState,
}

/// Selected presentation capabilities for a single frontend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrontendProtocol {
    task_history: bool,
    task_snapshot: bool,
    terminal_outcome: bool,
}

impl FrontendProtocol {
    /// Select capabilities for an explicitly requested protocol version.
    /// Unknown optional names are ignored and unknown required names fail.
    pub fn negotiate(
        version: u16,
        required: &[&str],
        optional: &[&str],
    ) -> Result<Self, FrontendInitError> {
        if version != FRONTEND_PROTOCOL_VERSION {
            return Err(FrontendInitError::UnsupportedVersion);
        }
        if required.iter().any(|name| {
            !matches!(
                *name,
                TASK_HISTORY_CAPABILITY
                    | TASK_SNAPSHOT_CAPABILITY
                    | TASK_TERMINAL_OUTCOME_CAPABILITY
            )
        }) {
            return Err(FrontendInitError::UnsupportedRequiredCapability);
        }
        Ok(Self {
            task_history: required.contains(&TASK_HISTORY_CAPABILITY)
                || optional.contains(&TASK_HISTORY_CAPABILITY),
            task_snapshot: required.contains(&TASK_SNAPSHOT_CAPABILITY)
                || optional.contains(&TASK_SNAPSHOT_CAPABILITY),
            terminal_outcome: required.contains(&TASK_TERMINAL_OUTCOME_CAPABILITY)
                || optional.contains(&TASK_TERMINAL_OUTCOME_CAPABILITY),
        })
    }

    pub fn version(&self) -> u16 {
        FRONTEND_PROTOCOL_VERSION
    }

    pub fn supports_task_history(&self) -> bool {
        self.task_history
    }

    pub fn supports_task_snapshot(&self) -> bool {
        self.task_snapshot
    }

    /// Project an authoritative terminal event for an already authorized task and turn.
    ///
    /// A running task is not a terminal outcome. A saved pause requires host
    /// persistence evidence and is not produced by this read. This never
    /// changes task state or grants permission to control it. The host must
    /// supply the turn ID of the invocation whose result it is presenting.
    pub fn project_terminal_outcome(
        &self,
        session: &TaskSession,
        task_id: Uuid,
        turn_id: Uuid,
    ) -> Result<Option<StreamEvent>, FrontendTerminalOutcomeError> {
        if !self.terminal_outcome {
            return Err(FrontendTerminalOutcomeError::CapabilityNotNegotiated);
        }
        project_task_outcome(session, task_id, turn_id, false)
            .map_err(|_| FrontendTerminalOutcomeError::TaskOrTurnNotFound)
    }

    /// Read current state and both history positions from the same authorized
    /// task view. The host must already have authorized the caller to read it.
    /// The snapshot carries neither tool authority nor a saved checkpoint.
    ///
    /// Use [`FrontendTaskSnapshot::state`] for task status. A successful
    /// [`FrontendTaskSnapshot::latest_turn`] does not imply task success:
    /// required completion checks can still leave the task failed. Reading
    /// a snapshot does not run those checks or disclose their evidence.
    ///
    /// The state counts use the task's existing turns, without copying them.
    /// A snapshot-only frontend can observe a task even when it does not
    /// support history pages. A newer pending turn does not imply that the
    /// earlier running turn stopped, or that the task was saved.
    ///
    /// ```
    /// use krypper::frontend::{
    ///     FrontendProtocol, FRONTEND_PROTOCOL_VERSION, TASK_SNAPSHOT_CAPABILITY,
    /// };
    /// use krypper::task_lifecycle::{TaskSession, TaskState, TurnState};
    ///
    /// let client = FrontendProtocol::negotiate(
    ///     FRONTEND_PROTOCOL_VERSION, &[TASK_SNAPSHOT_CAPABILITY], &[],
    /// )?;
    /// // Host setup: the observer has already been authorized to read this task.
    /// let mut session = TaskSession::new();
    /// let task = session.create_task("Synthetic task");
    /// let task_id = task.id();
    /// task.transition(TaskState::Running)?;
    /// let running = task.create_turn()?;
    /// task.transition_turn(running, TurnState::Running)?;
    /// let newest = task.create_turn()?;
    ///
    /// let view = client.task_snapshot(&session, task_id)?;
    /// assert_eq!(view.state, TaskState::Running);
    /// let turn = view.latest_turn.expect("host created a turn");
    /// assert_eq!(turn.id(), newest);
    /// assert_eq!(turn.state(), TurnState::Pending);
    /// assert_eq!(view.pending_turn_count, 1);
    /// assert_eq!(view.running_turn_count, 1);
    /// assert!(!client.supports_task_history());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn task_snapshot(
        &self,
        session: &TaskSession,
        task_id: Uuid,
    ) -> Result<FrontendTaskSnapshot, FrontendSnapshotError> {
        if !self.task_snapshot {
            return Err(FrontendSnapshotError::CapabilityNotNegotiated);
        }
        let task = session
            .get_task(task_id)
            .ok_or(FrontendSnapshotError::TaskNotFound)?;
        let positions = task.history_high_water_marks();
        let turns = task.turns();
        let (mut pending_turn_count, mut running_turn_count) = (0, 0);
        for turn in turns {
            match turn.state() {
                TurnState::Pending => pending_turn_count += 1,
                TurnState::Running => running_turn_count += 1,
                _ => {}
            }
        }
        Ok(FrontendTaskSnapshot {
            session_id: session.id(),
            task_id,
            state: task.state(),
            latest_turn: turns.last().map(TurnSnapshot::from_turn),
            pending_turn_count,
            running_turn_count,
            history_baseline: history_cursor_at_validated_positions(session, task_id, positions),
        })
    }

    /// Inspect checkpoint bytes the host has already authorized this caller
    /// to read. Uses TaskSession's size, schema, and workspace validation
    /// against the current directory. No path is opened for checkpoint bytes,
    /// no task is run or resumed, and the checkpoint is not modified.
    ///
    /// This is a saved summary, deliberately without a live history cursor.
    /// Negotiation and validated IDs do not grant execution authority.
    pub fn inspect_saved_task(
        &self,
        bytes: &[u8],
    ) -> Result<FrontendSavedTask, FrontendSavedTaskError> {
        if !self.task_snapshot {
            return Err(FrontendSavedTaskError::CapabilityNotNegotiated);
        }
        let session = TaskSession::restore_checkpoint(bytes)
            .map_err(|_| FrontendSavedTaskError::InvalidCheckpoint)?;
        let [task] = session.list_tasks() else {
            return Err(FrontendSavedTaskError::ExpectedSingleTask);
        };
        Ok(FrontendSavedTask {
            session_id: session.id(),
            task_id: task.id(),
            state: task.state(),
        })
    }

    /// Prepare an owned page for a task the host has already authorized this
    /// caller to read. This method is not an access check. Do not expose a
    /// session or task solely on the basis of a successful negotiation.
    ///
    /// TaskSession still owns identity, history and cursor validation. The
    /// frontend must acknowledge only records it has accepted.
    ///
    /// The prepared page owns the records from this read.
    /// [`has_more`](crate::streaming::LiveTaskHistoryProgress::has_more)
    /// reflects backlog at preparation time, not task completion or later
    /// host activity. To observe new records, prepare another page using
    /// the last accepted cursor, even after a page reports no more backlog.
    pub fn prepare_task_history(
        &self,
        session: &TaskSession,
        task_id: Uuid,
        after: Option<TaskHistoryCursor>,
        limit_per_log: usize,
    ) -> Result<LiveTaskHistoryPage, FrontendHistoryError> {
        if !self.task_history {
            return Err(FrontendHistoryError::CapabilityNotNegotiated);
        }
        prepare_live_task_history_page(session, task_id, after, limit_per_log)
            .map_err(FrontendHistoryError::History)
    }
}
