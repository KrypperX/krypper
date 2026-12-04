mod live;

pub use live::{
    prepare_live_task_history_page, LiveTaskHistoryDeliveryError, LiveTaskHistoryPage,
    LiveTaskHistoryProgress,
};

use crate::task_lifecycle::{TaskActivityEvent, TaskHistoryEvent, TaskSession};
use std::fmt;
use uuid::Uuid;

/// Maximum number of records returned from each history in one read.
pub const MAX_HISTORY_PAGE_PER_LOG: usize = 128;

/// Independent, acknowledged positions in a single live task history.
///
/// A cursor is a read position, not a permission or a stream sequence number.
/// Restoring a checkpoint deliberately invalidates cursors from prior instances
/// because the same checkpoint can produce independent continuations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskHistoryCursor {
    epoch: Uuid,
    task_id: Uuid,
    lifecycle_position: u64,
    activity_position: u64,
}

impl TaskHistoryCursor {
    pub fn lifecycle_position(self) -> u64 {
        self.lifecycle_position
    }

    pub fn activity_position(self) -> u64 {
        self.activity_position
    }
}

/// One bounded read of existing records. There is no order between the two logs.
#[derive(Debug)]
pub struct TaskHistoryPage<'a> {
    pub lifecycle: &'a [TaskHistoryEvent],
    pub activity: &'a [TaskActivityEvent],
    /// Retain this only after the consumer has accepted both sets of records.
    pub next: TaskHistoryCursor,
    /// More records were already available when this page was read.
    pub has_more: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskHistoryReadError {
    InvalidLimit,
    TaskNotFound,
    CursorForDifferentTask,
    ExpiredCursor,
    PositionAhead,
}

impl fmt::Display for TaskHistoryReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InvalidLimit => "history page limit is out of range",
            Self::TaskNotFound => "task does not exist in this session",
            Self::CursorForDifferentTask => "history cursor belongs to a different task",
            Self::ExpiredCursor => "history cursor belongs to a different session instance",
            Self::PositionAhead => "history position is ahead of available records",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for TaskHistoryReadError {}

/// Read a bounded page from the existing task history and activity history.
///
/// Start with `None` or pass a cursor from the same live session and task.
/// The caller must already be authorized to read the task. No event store,
/// aggregate ordering, acknowledgement, or replay of tool actions is implied.
/// After checkpoint restore, restart from `None` and rebuild the consumer's
/// view; do not append to the old view as though the histories were identical.
pub fn read_task_history_page(
    session: &TaskSession,
    task_id: Uuid,
    after: Option<TaskHistoryCursor>,
    limit_per_log: usize,
) -> Result<TaskHistoryPage<'_>, TaskHistoryReadError> {
    use TaskHistoryReadError as Error;
    if !(1..=MAX_HISTORY_PAGE_PER_LOG).contains(&limit_per_log) {
        return Err(Error::InvalidLimit);
    }
    let task = session.get_task(task_id).ok_or(Error::TaskNotFound)?;
    let epoch = session.history_epoch();
    let after = after.unwrap_or(TaskHistoryCursor {
        epoch,
        task_id,
        lifecycle_position: 0,
        activity_position: 0,
    });
    if after.epoch != epoch {
        return Err(Error::ExpiredCursor);
    }
    if after.task_id != task_id {
        return Err(Error::CursorForDifferentTask);
    }

    read_from_cursor(task, after, limit_per_log)
}

/// Use caller-validated positions from one immutable persisted snapshot.
/// Not for live stream numbers or cursors whose snapshot identity is unknown.
pub(crate) fn read_checkpoint_history_page(
    session: &TaskSession,
    task_id: Uuid,
    positions: (u64, u64),
    limit_per_log: usize,
) -> Result<TaskHistoryPage<'_>, TaskHistoryReadError> {
    read_task_history_page(
        session,
        task_id,
        Some(history_cursor_at_validated_positions(
            session, task_id, positions,
        )),
        limit_per_log,
    )
}

/// Bind already-validated checkpoint positions to the current live session.
pub(crate) fn history_cursor_at_validated_positions(
    session: &TaskSession,
    task_id: Uuid,
    positions: (u64, u64),
) -> TaskHistoryCursor {
    TaskHistoryCursor {
        epoch: session.history_epoch(),
        task_id,
        lifecycle_position: positions.0,
        activity_position: positions.1,
    }
}

fn read_from_cursor(
    task: &crate::task_lifecycle::Task,
    after: TaskHistoryCursor,
    limit_per_log: usize,
) -> Result<TaskHistoryPage<'_>, TaskHistoryReadError> {
    let (lifecycle, lifecycle_more) =
        page(task.history(), after.lifecycle_position, limit_per_log)?;
    let (activity, activity_more) = page(
        task.activity_history(),
        after.activity_position,
        limit_per_log,
    )?;
    Ok(TaskHistoryPage {
        lifecycle,
        activity,
        next: TaskHistoryCursor {
            lifecycle_position: lifecycle
                .last()
                .map_or(after.lifecycle_position, TaskHistoryEvent::sequence),
            activity_position: activity
                .last()
                .map_or(after.activity_position, TaskActivityEvent::sequence),
            ..after
        },
        has_more: lifecycle_more || activity_more,
    })
}

fn page<T>(records: &[T], after: u64, limit: usize) -> Result<(&[T], bool), TaskHistoryReadError> {
    // Core guarantees both histories are contiguous and start at sequence 1,
    // including after checkpoint validation. Offset zero means no records read.
    let offset = usize::try_from(after).map_err(|_| TaskHistoryReadError::PositionAhead)?;
    let rest = records
        .get(offset..)
        .ok_or(TaskHistoryReadError::PositionAhead)?;
    Ok((&rest[..rest.len().min(limit)], rest.len() > limit))
}
