//! Execution of one decision-selected workspace action.

mod workspace;

use super::types::{ActionExecution, MAX_READ_RANGE_BYTES, MAX_READ_RANGE_LINES};
use crate::contracts::goal_turn::{GoalTurnError, WorkspaceAction, WorkspaceObservation};
use crate::task_lifecycle::TaskSession;
use std::fmt;
use uuid::Uuid;

pub(super) fn execute_action_with_revision(
    session: &TaskSession,
    task_id: Uuid,
    turn_id: Uuid,
    action: &WorkspaceAction,
    expected_revision: Option<&str>,
) -> Result<ActionExecution, GoalTurnError> {
    if session.task_cancellation_requested(task_id) {
        return Ok(ActionExecution::Cancel);
    }
    match action {
        WorkspaceAction::OfflineCargoTest { test_filter } => {
            let result = session
                .run_offline_cargo_tests(task_id, turn_id, test_filter.as_deref())
                .map_err(GoalTurnError::WorkspaceRead)?;
            let error = GoalTurnError::Process(result.outcome);
            let succeeded = result.succeeded();
            let observation = WorkspaceObservation::ProcessFinished { result };
            let cancelled = matches!(
                &observation,
                WorkspaceObservation::ProcessFinished { result }
                    if result.outcome == crate::ProcessOutcome::Cancelled
            ) && session.task_cancellation_requested(task_id);
            Ok(if cancelled || succeeded {
                ActionExecution::Observation(observation)
            } else {
                ActionExecution::Failed { observation, error }
            })
        }
        WorkspaceAction::OfflineReadOnlyExec { request } => {
            let result = session
                .run_offline_read_only_exec(task_id, turn_id, request)
                .map_err(GoalTurnError::WorkspaceRead)?;
            let error = GoalTurnError::ReadOnlyProcess(result.outcome);
            let succeeded = result.succeeded();
            let observation = WorkspaceObservation::ProcessFinished { result };
            Ok(if succeeded {
                ActionExecution::Observation(observation)
            } else {
                ActionExecution::Failed { observation, error }
            })
        }
        WorkspaceAction::OfflineBoundedWorkspaceExec { request } => {
            let result = session
                .run_offline_bounded_workspace_exec(task_id, turn_id, request)
                .map_err(GoalTurnError::WorkspaceRead)?;
            let error = GoalTurnError::BoundedWorkspaceProcess(result.outcome);
            let succeeded = result.succeeded();
            let observation = WorkspaceObservation::ProcessFinished { result };
            Ok(if succeeded {
                ActionExecution::Observation(observation)
            } else {
                ActionExecution::Failed { observation, error }
            })
        }
        WorkspaceAction::FullAccessHostProcess { request } => {
            let result = session
                .run_full_access_host_process(task_id, turn_id, request)
                .map_err(GoalTurnError::WorkspaceRead)?;
            let error = GoalTurnError::Process(result.outcome);
            let succeeded = result.succeeded();
            let observation = WorkspaceObservation::ProcessFinished { result };
            let cancelled = matches!(
                &observation,
                WorkspaceObservation::ProcessFinished { result }
                    if result.outcome == crate::ProcessOutcome::Cancelled
            ) && session.task_cancellation_requested(task_id);
            Ok(if cancelled || succeeded {
                ActionExecution::Observation(observation)
            } else {
                ActionExecution::Failed { observation, error }
            })
        }
        WorkspaceAction::ReadFile { .. }
        | WorkspaceAction::ReadRange { .. }
        | WorkspaceAction::ListDirectory { .. }
        | WorkspaceAction::CreateFile { .. }
        | WorkspaceAction::CreateDirectory { .. }
        | WorkspaceAction::ReplaceText { .. }
        | WorkspaceAction::ApplyPatch { .. }
        | WorkspaceAction::SearchText { .. }
        | WorkspaceAction::SearchTreeText { .. } => {
            workspace::execute_workspace_action_with_revision(
                session,
                task_id,
                turn_id,
                action,
                expected_revision,
            )
        }
        WorkspaceAction::Complete { result } => Ok(ActionExecution::Complete(result.clone())),
        WorkspaceAction::Continue => Ok(ActionExecution::Continue),
        WorkspaceAction::Cancel => Ok(ActionExecution::Cancel),
        WorkspaceAction::Extension { name, .. } => {
            let error = GoalTurnError::UnsupportedAction {
                action: name.clone(),
            };
            Ok(ActionExecution::Failed {
                observation: WorkspaceObservation::ActionFailed {
                    action: WorkspaceAction::Unsupported {
                        action: name.clone(),
                    },
                    error: error.clone(),
                },
                error,
            })
        }
        WorkspaceAction::Unsupported { action: name } => {
            // Registered extensions use the argument-aware variant before this
            // dispatcher. Plain unsupported actions must never gain authority.
            let error = GoalTurnError::UnsupportedAction {
                action: name.clone(),
            };
            Ok(ActionExecution::Failed {
                observation: WorkspaceObservation::ActionFailed {
                    action: action.clone(),
                    error: error.clone(),
                },
                error,
            })
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ReadRangeError {
    StartLineMustBePositive,
    LineCountMustBePositive,
    LineCountExceedsLimit,
    StartLineDoesNotExist { requested: usize },
    ExcerptExceedsByteLimit,
}

impl fmt::Display for ReadRangeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StartLineMustBePositive => formatter.write_str("starting line must be positive"),
            Self::LineCountMustBePositive => formatter.write_str("line count must be positive"),
            Self::LineCountExceedsLimit => {
                formatter.write_str("requested line count exceeds 200 lines")
            }
            Self::StartLineDoesNotExist { requested } => {
                write!(formatter, "starting line {requested} does not exist")
            }
            Self::ExcerptExceedsByteLimit => formatter.write_str("selected excerpt exceeds 64 KiB"),
        }
    }
}

impl std::error::Error for ReadRangeError {}

pub(super) fn validate_read_range(
    start_line: usize,
    max_lines: usize,
) -> Result<(), ReadRangeError> {
    if start_line == 0 {
        return Err(ReadRangeError::StartLineMustBePositive);
    }
    if max_lines == 0 {
        return Err(ReadRangeError::LineCountMustBePositive);
    }
    if max_lines > MAX_READ_RANGE_LINES {
        return Err(ReadRangeError::LineCountExceedsLimit);
    }
    Ok(())
}
pub(super) fn select_read_range(
    contents: &str,
    start_line: usize,
    max_lines: usize,
) -> Result<(usize, usize, String), ReadRangeError> {
    let lines = contents
        .lines()
        .skip(start_line - 1)
        .take(max_lines)
        .collect::<Vec<_>>();
    if lines.is_empty() {
        return Err(ReadRangeError::StartLineDoesNotExist {
            requested: start_line,
        });
    }

    let excerpt = lines.join("\n");
    if excerpt.len() > MAX_READ_RANGE_BYTES {
        return Err(ReadRangeError::ExcerptExceedsByteLimit);
    }
    let end_line = start_line + lines.len() - 1;
    Ok((start_line, end_line, excerpt))
}

#[cfg(test)]
mod read_range_error_tests {
    use super::{select_read_range, validate_read_range, ReadRangeError};
    use super::{MAX_READ_RANGE_BYTES, MAX_READ_RANGE_LINES};

    #[test]
    fn range_validation_returns_typed_errors() {
        assert_eq!(
            validate_read_range(0, 1),
            Err(ReadRangeError::StartLineMustBePositive)
        );
        assert_eq!(
            validate_read_range(1, 0),
            Err(ReadRangeError::LineCountMustBePositive)
        );
        assert_eq!(
            validate_read_range(1, MAX_READ_RANGE_LINES + 1),
            Err(ReadRangeError::LineCountExceedsLimit)
        );
    }

    #[test]
    fn range_selection_returns_typed_errors() {
        assert_eq!(
            select_read_range("one\n", 2, 1),
            Err(ReadRangeError::StartLineDoesNotExist { requested: 2 })
        );

        let oversized = "x".repeat(MAX_READ_RANGE_BYTES + 1);
        assert_eq!(
            select_read_range(&oversized, 1, 1),
            Err(ReadRangeError::ExcerptExceedsByteLimit)
        );
    }
}
