use serde::{Deserialize, Serialize};

use super::emitter::{EmitError, EventSink, StreamEmitter};
use super::events::{StreamEvent, TaskLifecycleTransition};
use super::replay::TaskHistoryPage;
use crate::task_lifecycle::{TaskActivityEvent, TaskHistoryEvent, TaskHistoryTransition};

/// Read-only projection of the authoritative TaskSession snapshot.
///
/// Lifecycle and activity positions are independent. This function does not
/// synthesize a total ordering or copy any workspace or model payloads.
pub fn snapshot_positions(session: &crate::task_lifecycle::TaskSession) -> Vec<ActivityPosition> {
    session
        .snapshot()
        .tasks()
        .iter()
        .map(|task| {
            ActivityPosition::new(
                task.id().to_string(),
                task.lifecycle_sequence_high_water(),
                task.activity_sequence_high_water(),
            )
        })
        .collect()
}

/// Projects existing metadata-only task positions into versioned stream events.
///
/// # Invariants
/// - Only reads the authoritative TaskSession snapshot.
/// - Lifecycle and activity high-water marks are independent.
/// - Does not emit goals, prompts, tool arguments, paths, or secrets.
/// - Sink failure stops projection without changing task or checkpoint state.
/// - Stream-local sequence numbers are not history cursors or replay tokens.
///
/// # Errors
/// Propagates sequence exhaustion or sink delivery failure.
pub fn emit_activity_positions<S: EventSink>(
    session: &crate::task_lifecycle::TaskSession,
    emitter: &mut StreamEmitter<S>,
) -> Result<(), EmitError<S::Error>> {
    for position in snapshot_positions(session) {
        emitter.emit(StreamEvent::ActivityPositionUpdated {
            task_id: position.task_id,
            lifecycle_position: position.lifecycle_position,
            activity_position: position.activity_position,
        })?;
    }
    Ok(())
}

/// Emits only task positions that differ from a previously observed snapshot.
///
/// This is a read-only *snapshot comparison*, not history replay. It does not
/// infer missing events, combine independent histories, or create a cursor.
/// Consumers must retain their own prior positions; no runtime state is stored.
///
/// A task absent from `previous` is emitted even when both positions are zero.
/// A changed position is emitted with the existing stream-local sequence.
/// The caller must not advance its observed snapshot after a sink failure.
///
/// # Errors
/// Propagates sink failures or sequence exhaustion without mutating TaskSession.
pub fn emit_changed_activity_positions<S: EventSink>(
    session: &crate::task_lifecycle::TaskSession,
    previous: &[ActivityPosition],
    emitter: &mut StreamEmitter<S>,
) -> Result<(), EmitError<S::Error>> {
    for current in snapshot_positions(session) {
        let unchanged = previous.iter().any(|old| {
            old.task_id == current.task_id
                && old.lifecycle_position == current.lifecycle_position
                && old.activity_position == current.activity_position
        });
        if !unchanged {
            emitter.emit(StreamEvent::ActivityPositionUpdated {
                task_id: current.task_id,
                lifecycle_position: current.lifecycle_position,
                activity_position: current.activity_position,
            })?;
        }
    }
    Ok(())
}

/// Emits the lifecycle and activity records from one bounded TaskSession page.
///
/// Lifecycle records are delivered before activity records for deterministic
/// output; this delivery order does not establish a combined history order.
/// Their positions remain independent, while envelope sequence numbers only
/// record successful delivery order. The caller may retain `page.next` only
/// after this function succeeds. On a partial sink failure, retrying the page
/// can redeliver a prefix, so consumers should deduplicate by task and the
/// corresponding history position. No task/turn state or cursor is mutated.
///
/// Activity events carry only the validated bounded call ID associated with
/// their authoritative TaskSession record, when one was supplied.
pub fn emit_task_history_page<S: EventSink>(
    page: &TaskHistoryPage<'_>,
    emitter: &mut StreamEmitter<S>,
) -> Result<(), EmitError<S::Error>> {
    for event in page.lifecycle {
        emitter.emit(project_task_lifecycle_event(event))?;
    }
    for event in page.activity {
        emitter.emit(project_task_activity_event(event))?;
    }
    Ok(())
}

pub(crate) fn project_task_lifecycle_event(event: &TaskHistoryEvent) -> StreamEvent {
    let transition = match event.transition() {
        TaskHistoryTransition::Task {
            previous_state,
            new_state,
        } => TaskLifecycleTransition::Task {
            from: previous_state,
            to: new_state,
        },
        TaskHistoryTransition::TurnCreated {
            turn_id,
            initial_state,
        } => TaskLifecycleTransition::TurnCreated {
            turn_id: turn_id.to_string(),
            state: initial_state,
        },
        TaskHistoryTransition::Turn {
            turn_id,
            previous_state,
            new_state,
        } => TaskLifecycleTransition::Turn {
            turn_id: turn_id.to_string(),
            from: previous_state,
            to: new_state,
        },
    };
    StreamEvent::TaskLifecycleChanged {
        task_id: event.task_id().to_string(),
        history_position: event.sequence(),
        transition,
    }
}

pub(crate) fn project_task_activity_event(event: &TaskActivityEvent) -> StreamEvent {
    StreamEvent::TaskActivityRecorded {
        task_id: event.task_id().to_string(),
        turn_id: event.turn_id().to_string(),
        activity_position: event.sequence(),
        kind: event.summary().kind(),
        tool_call_id: event
            .tool_call_id()
            .map(|tool_call_id| tool_call_id.as_str().to_owned()),
    }
}

/// A metadata-only projection from an already-authoritative runtime record.
/// Deliberately excludes any user text, tool arguments and workspace data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityPosition {
    pub task_id: String,
    pub lifecycle_position: u64,
    pub activity_position: u64,
}

impl ActivityPosition {
    pub fn new(task_id: String, lifecycle_position: u64, activity_position: u64) -> Self {
        Self {
            task_id,
            lifecycle_position,
            activity_position,
        }
    }
}

/// Reads authoritative task/turn state. The invocation supplies checkpoint
/// evidence only after persistence succeeds; a running task alone is not paused.
pub(crate) fn project_task_outcome(
    session: &crate::task_lifecycle::TaskSession,
    task_id: uuid::Uuid,
    turn_id: uuid::Uuid,
    checkpoint_saved: bool,
) -> std::io::Result<Option<StreamEvent>> {
    use super::events::TaskInvocationOutcome as Outcome;
    use crate::task_lifecycle::TaskState;

    let task = session
        .get_task(task_id)
        .ok_or_else(|| std::io::Error::other("task was not found in its session"))?;
    let turn = task
        .get_turn(turn_id)
        .ok_or_else(|| std::io::Error::other("turn was not found in its task"))?;
    let outcome = match task.state() {
        TaskState::Succeeded => Outcome::Succeeded,
        TaskState::Failed => Outcome::Failed,
        TaskState::Cancelled => Outcome::Cancelled,
        TaskState::Running if checkpoint_saved => Outcome::Paused,
        TaskState::Pending | TaskState::Running => return Ok(None),
    };
    Ok(Some(StreamEvent::TaskOutcome {
        task_id: task.id().to_string(),
        turn_id: turn.id().to_string(),
        outcome,
    }))
}
