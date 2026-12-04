//! Observe an authorized in-memory task, recover a current view after a
//! checkpoint restore, and stream only newer metadata to a caller-owned sink.

use krypper::frontend::{
    FrontendHistoryError, FrontendProtocol, FRONTEND_PROTOCOL_VERSION, TASK_HISTORY_CAPABILITY,
    TASK_SNAPSHOT_CAPABILITY,
};
use krypper::streaming::{JsonlSink, StreamEmitter, TaskHistoryReadError};
use krypper::task_lifecycle::{TaskSession, TaskState, TurnOutcome, TurnState};
use std::error::Error;
use std::io::{self, Write};

const PRIVATE_GOAL: &str = "headless example internal goal";
const PRIVATE_RESULT: &str = "headless example internal turn result";

fn run_example(output: &mut impl Write) -> Result<(), Box<dyn Error>> {
    let client = FrontendProtocol::negotiate(
        FRONTEND_PROTOCOL_VERSION,
        &[TASK_SNAPSHOT_CAPABILITY, TASK_HISTORY_CAPABILITY],
        &[],
    )
    .map_err(|err| io::Error::other(format!("frontend negotiation failed: {err:?}")))?;

    // Host side: the sample owns this in-memory task. A real host must grant
    // read access independently of the frontend's negotiated capabilities.
    let mut original = TaskSession::new();
    let task = original.create_task(PRIVATE_GOAL);
    task.transition(TaskState::Running)?;
    let task_id = task.id();

    let before = client
        .task_snapshot(&original, task_id)
        .map_err(|err| io::Error::other(format!("initial snapshot failed: {err:?}")))?;
    let mut restored = TaskSession::restore_checkpoint(&original.export_checkpoint()?)?;

    // Observer side: start a new current-state view only for a typed expired
    // cursor. Other errors are not a reason to discard the existing view.
    let fresh =
        match client.prepare_task_history(&restored, task_id, Some(before.history_baseline), 1) {
            Err(FrontendHistoryError::History(TaskHistoryReadError::ExpiredCursor)) => client
                .task_snapshot(&restored, task_id)
                .map_err(|err| io::Error::other(format!("replacement snapshot failed: {err:?}")))?,
            Err(err) => {
                return Err(io::Error::other(format!("history read failed: {err:?}")).into())
            }
            Ok(_) => return Err(io::Error::other("restored session accepted old cursor").into()),
        };
    if fresh.session_id != before.session_id || fresh.task_id != before.task_id {
        return Err(io::Error::other("restored view did not match the original task").into());
    }

    // Host side: simulate later progress, without a provider or a tool.
    let task = restored
        .get_task_mut(task_id)
        .ok_or_else(|| io::Error::other("restored task missing"))?;
    let turn_id = task.create_turn()?;
    task.transition_turn(turn_id, TurnState::Running)?;
    restored.complete_turn(
        task_id,
        turn_id,
        TurnOutcome::Success {
            result: PRIVATE_RESULT.into(),
        },
    )?;
    restored
        .get_task_mut(task_id)
        .ok_or_else(|| io::Error::other("completed task missing"))?
        .transition(TaskState::Succeeded)?;

    // Observer side: drain bounded pages and advance after delivery. A failed
    // write exits this example rather than assuming the frame was accepted.
    let mut after = fresh.history_baseline;
    let mut emitter = StreamEmitter::new(JsonlSink::new(output));
    loop {
        let page = client
            .prepare_task_history(&restored, task_id, Some(after), 1)
            .map_err(|err| io::Error::other(format!("history read failed: {err:?}")))?;
        let progress = page
            .deliver(&mut emitter)
            .map_err(|err| io::Error::other(format!("history delivery failed: {:?}", err.cause)))?;
        after = progress.acknowledged;
        if !progress.has_more {
            return Ok(());
        }
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    run_example(&mut io::stdout().lock())
}

#[cfg(test)]
mod tests {
    use super::*;
    use krypper::streaming::{StreamEnvelope, StreamEvent, TaskLifecycleTransition};

    #[test]
    fn prints_new_lifecycle_records_without_goal_or_turn_result() {
        let mut output = Vec::new();
        run_example(&mut output).unwrap();
        let jsonl = String::from_utf8(output).unwrap();
        assert!(!jsonl.contains(PRIVATE_GOAL));
        assert!(!jsonl.contains(PRIVATE_RESULT));
        let events: Vec<StreamEnvelope> = jsonl
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events.len(), 4);
        let first_task_id = match &events[0].event {
            StreamEvent::TaskLifecycleChanged { task_id, .. } => task_id,
            other => panic!("expected lifecycle record, got {other:?}"),
        };
        for (index, record) in events.iter().enumerate() {
            assert!(matches!(
                &record.event,
                StreamEvent::TaskLifecycleChanged { task_id, history_position, .. }
                    if task_id == first_task_id && *history_position == index as u64 + 2
            ));
        }
        assert!(matches!(
            &events[3].event,
            StreamEvent::TaskLifecycleChanged {
                transition: TaskLifecycleTransition::Task { to, .. },
                ..
            } if *to == TaskState::Succeeded
        ));
    }
}
