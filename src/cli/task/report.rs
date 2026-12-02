use super::super::outcome::write_turn_outcome;
use super::snapshot_task_and_turn_state;
use super::verified_task::VerifiedTaskReport;
use crate::harness::execution::GoalTurnResult;
use crate::task_lifecycle::{TaskSession, TaskState};
use std::io::{self, Write};
use std::path::Path;
use uuid::Uuid;

pub(super) struct TaskReport<'a> {
    pub(super) turn_results: &'a [GoalTurnResult],
    pub(super) paused_checkpoint: Option<&'a Path>,
    pub(super) verified_report: Option<&'a VerifiedTaskReport>,
    pub(super) actions_taken: usize,
    pub(super) max_actions: usize,
}

pub(super) fn write_task_report(
    output: &mut dyn Write,
    session: &TaskSession,
    task_id: Uuid,
    turn_id: Uuid,
    report: TaskReport<'_>,
) -> io::Result<TaskState> {
    let TaskReport {
        turn_results,
        paused_checkpoint,
        verified_report,
        actions_taken,
        max_actions,
    } = report;
    let task = session
        .get_task(task_id)
        .ok_or_else(|| io::Error::other("task was not found in its session"))?;
    let result = turn_results
        .last()
        .ok_or_else(|| io::Error::other("task did not produce a turn result"))?;
    let turn = task
        .get_turn(turn_id)
        .ok_or_else(|| io::Error::other("turn was not found in its task"))?;
    let (task_state, turn_state) = snapshot_task_and_turn_state(session, task_id, turn_id)?;

    if turn_results.len() > 1 {
        writeln!(output, "Turn results (in order):")?;
        for (index, turn_result) in turn_results.iter().enumerate() {
            write_turn_outcome(
                output,
                &format!("Turn {} result: ", index + 1),
                turn_result.outcome(),
            )?;
            writeln!(
                output,
                "Turn {} actions: {}",
                index + 1,
                turn_result.actions_taken()
            )?;
        }
    }

    writeln!(output, "Task state: {task_state}")?;
    let task_outcome = if paused_checkpoint.is_some() {
        "paused (still running)"
    } else {
        match task_state {
            TaskState::Succeeded => "succeeded",
            TaskState::Failed => "failed",
            TaskState::Cancelled => "cancelled by caller",
            TaskState::Pending | TaskState::Running => "still running",
        }
    };
    writeln!(output, "Task outcome: {task_outcome}")?;
    if let Some(path) = paused_checkpoint {
        writeln!(output, "Checkpoint saved: {}", path.display())?;
    }
    writeln!(output, "Turn state: {turn_state}")?;
    write_turn_outcome(output, "Turn outcome: ", result.outcome())?;
    writeln!(output, "Actions: {actions_taken}/{max_actions}")?;
    if let Some(report) = verified_report {
        writeln!(output, "Verification: {:?}", report.verification.status)?;
        if let Some(status) = report.test_verification {
            writeln!(output, "Test verification: {status:?}")?;
        }
        for check in &report.verification.checks {
            write!(output, "- {}: {:?}", check.description, check.status)?;
            if let Some(summary) = check.evidence_summary.as_deref() {
                write!(output, " ({summary})")?;
            }
            writeln!(output)?;
        }
        writeln!(output, "Correction: {}", report.correction_status)?;
        writeln!(output, "Stop reason: {:?}", report.stop_reason)?;
        writeln!(output, "Actions remaining: {}", max_actions - actions_taken)?;
    }

    if task.turns().len() > 1 {
        writeln!(output, "Task/turn lifecycle history (metadata only):")?;
        for event in task.history() {
            writeln!(
                output,
                "- sequence {}: {:?}",
                event.sequence(),
                event.transition()
            )?;
        }
    }

    writeln!(output, "Task lifecycle history (metadata only):")?;
    for event in task.events() {
        writeln!(
            output,
            "- sequence {}: task_transition {} -> {}",
            event.sequence(),
            event.previous_state(),
            event.new_state()
        )?;
    }
    writeln!(output, "Turn lifecycle history (metadata only):")?;
    for event in turn.events() {
        writeln!(
            output,
            "- sequence {}: turn_transition {} -> {}",
            event.sequence(),
            event.previous_state(),
            event.new_state()
        )?;
    }

    writeln!(output, "Activity history (metadata only):")?;
    if task.turns().len() == 1 {
        for summary in turn.activity_history() {
            writeln!(output, "- {summary:?}")?;
        }
    } else {
        for event in task.activity_history() {
            writeln!(
                output,
                "- sequence {}: {:?}",
                event.sequence(),
                event.summary()
            )?;
        }
    }

    Ok(task_state)
}
