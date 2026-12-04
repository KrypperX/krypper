//! Execution of workspace read, write, and search actions.

use super::super::types::ActionExecution;
use super::{select_read_range, validate_read_range};
use crate::contracts::goal_turn::{GoalTurnError, WorkspaceAction, WorkspaceObservation};
use crate::task_lifecycle::{
    TaskSession, WorkspaceCreateDirectoryError, WorkspaceListError, WorkspaceReadError,
    WorkspaceReplaceError, WorkspaceSearchError, WorkspaceWriteError,
};
use uuid::Uuid;

pub(super) fn execute_workspace_action_with_revision(
    session: &TaskSession,
    task_id: Uuid,
    turn_id: Uuid,
    action: &WorkspaceAction,
    expected_revision: Option<&str>,
) -> Result<ActionExecution, GoalTurnError> {
    match action {
        WorkspaceAction::ReadFile { path } => {
            match session.read_workspace_file(task_id, turn_id, path) {
                Ok(contents) => Ok(ActionExecution::Observation(
                    WorkspaceObservation::FileRead {
                        path: path.clone(),
                        contents,
                    },
                )),
                Err(error @ WorkspaceReadError::File { .. }) => {
                    let error = GoalTurnError::WorkspaceRead(error);
                    Ok(ActionExecution::Failed {
                        observation: WorkspaceObservation::ActionFailed {
                            action: action.clone(),
                            error: error.clone(),
                        },
                        error,
                    })
                }
                Err(error) => Err(GoalTurnError::WorkspaceRead(error)),
            }
        }
        WorkspaceAction::ReadRange {
            path,
            start_line,
            max_lines,
        } => {
            let result = validate_read_range(*start_line, *max_lines)
                .map_err(|error| WorkspaceReadError::File {
                    message: error.to_string(),
                })
                .and_then(|()| session.read_workspace_file(task_id, turn_id, path))
                .and_then(|contents| {
                    select_read_range(&contents, *start_line, *max_lines).map_err(|error| {
                        WorkspaceReadError::File {
                            message: error.to_string(),
                        }
                    })
                });
            match result {
                Ok((start_line, end_line, excerpt)) => Ok(ActionExecution::Observation(
                    WorkspaceObservation::FileRangeRead {
                        path: path.clone(),
                        start_line,
                        end_line,
                        excerpt,
                    },
                )),
                Err(error @ WorkspaceReadError::File { .. }) => {
                    let error = GoalTurnError::WorkspaceRead(error);
                    Ok(ActionExecution::Failed {
                        observation: WorkspaceObservation::ActionFailed {
                            action: action.clone(),
                            error: error.clone(),
                        },
                        error,
                    })
                }
                Err(error) => Err(GoalTurnError::WorkspaceRead(error)),
            }
        }
        WorkspaceAction::ListDirectory { path } => {
            match session.list_workspace_directory(task_id, turn_id, path) {
                Ok(entries) => Ok(ActionExecution::Observation(
                    WorkspaceObservation::DirectoryListed {
                        path: path.clone(),
                        entries,
                    },
                )),
                Err(error @ WorkspaceListError::Directory { .. }) => {
                    let error = GoalTurnError::WorkspaceList(error);
                    Ok(ActionExecution::Failed {
                        observation: WorkspaceObservation::ActionFailed {
                            action: action.clone(),
                            error: error.clone(),
                        },
                        error,
                    })
                }
                Err(error) => Err(GoalTurnError::WorkspaceList(error)),
            }
        }
        WorkspaceAction::CreateFile { path, contents } => {
            match session.create_workspace_file(task_id, turn_id, path, contents) {
                Ok(()) => Ok(ActionExecution::Observation(
                    WorkspaceObservation::FileCreated {
                        path: path.clone(),
                        bytes_written: contents.len(),
                    },
                )),
                Err(error @ WorkspaceWriteError::File { .. }) => {
                    let error = GoalTurnError::WorkspaceWrite(error);
                    Ok(ActionExecution::Failed {
                        observation: WorkspaceObservation::FileCreationFailed {
                            path: path.clone(),
                            error: error.clone(),
                        },
                        error,
                    })
                }
                Err(error) => Err(GoalTurnError::WorkspaceWrite(error)),
            }
        }
        WorkspaceAction::CreateDirectory { path } => {
            match session.create_workspace_directory(task_id, turn_id, path) {
                Ok(()) => Ok(ActionExecution::Observation(
                    WorkspaceObservation::DirectoryCreated { path: path.clone() },
                )),
                Err(error @ WorkspaceCreateDirectoryError::Directory { .. }) => {
                    let error = GoalTurnError::WorkspaceDirectory(error);
                    Ok(ActionExecution::Failed {
                        observation: WorkspaceObservation::DirectoryCreationFailed {
                            path: path.clone(),
                            error: error.clone(),
                        },
                        error,
                    })
                }
                Err(error) => Err(GoalTurnError::WorkspaceDirectory(error)),
            }
        }
        WorkspaceAction::ReplaceText {
            path,
            match_text,
            replacement_text,
        } => match session.replace_workspace_text_with_revision(
            task_id,
            turn_id,
            path,
            match_text,
            replacement_text,
            expected_revision,
        ) {
            Ok(bytes_written) => Ok(ActionExecution::Observation(
                WorkspaceObservation::TextReplaced {
                    path: path.clone(),
                    bytes_written,
                },
            )),
            Err(error @ WorkspaceReplaceError::File { .. }) => {
                let error = GoalTurnError::WorkspaceReplace(error);
                Ok(ActionExecution::Failed {
                    observation: WorkspaceObservation::TextReplacementFailed {
                        path: path.clone(),
                        error: error.clone(),
                    },
                    error,
                })
            }
            Err(error) => Err(GoalTurnError::WorkspaceReplace(error)),
        },
        WorkspaceAction::ApplyPatch { path, patch } => {
            match session.apply_workspace_patch_with_revision(
                task_id,
                turn_id,
                path,
                patch,
                expected_revision,
            ) {
                Ok(evidence) => Ok(ActionExecution::Observation(
                    WorkspaceObservation::PatchApplied {
                        path: path.clone(),
                        bytes_written: evidence.bytes_written,
                        before_diff: evidence.before_diff,
                        after_diff: evidence.after_diff,
                    },
                )),
                Err(error @ WorkspaceReplaceError::File { .. }) => {
                    let error = GoalTurnError::WorkspaceReplace(error);
                    Ok(ActionExecution::Failed {
                        observation: WorkspaceObservation::PatchFailed {
                            path: path.clone(),
                            error: error.clone(),
                        },
                        error,
                    })
                }
                Err(error) => Err(GoalTurnError::WorkspaceReplace(error)),
            }
        }
        WorkspaceAction::SearchText { directory, query } => {
            match session.search_workspace_text(task_id, turn_id, directory, query) {
                Ok(locations) => Ok(ActionExecution::Observation(
                    WorkspaceObservation::TextSearched {
                        directory: directory.clone(),
                        locations,
                    },
                )),
                Err(error @ WorkspaceSearchError::Search { .. }) => {
                    let error = GoalTurnError::WorkspaceSearch(error);
                    Ok(ActionExecution::Failed {
                        observation: WorkspaceObservation::TextSearchFailed {
                            directory: directory.clone(),
                            error: error.clone(),
                        },
                        error,
                    })
                }
                Err(error) => Err(GoalTurnError::WorkspaceSearch(error)),
            }
        }
        WorkspaceAction::SearchTreeText { directory, query } => {
            match session.search_workspace_tree_text(task_id, turn_id, directory, query) {
                Ok(locations) => Ok(ActionExecution::Observation(
                    WorkspaceObservation::TreeTextSearched {
                        directory: directory.clone(),
                        locations,
                    },
                )),
                Err(error @ WorkspaceSearchError::Search { .. }) => {
                    let error = GoalTurnError::WorkspaceSearch(error);
                    Ok(ActionExecution::Failed {
                        observation: WorkspaceObservation::TreeTextSearchFailed {
                            directory: directory.clone(),
                            error: error.clone(),
                        },
                        error,
                    })
                }
                Err(error) => Err(GoalTurnError::WorkspaceSearch(error)),
            }
        }
        WorkspaceAction::OfflineCargoTest { .. }
        | WorkspaceAction::OfflineBoundedWorkspaceExec { .. }
        | WorkspaceAction::OfflineReadOnlyExec { .. }
        | WorkspaceAction::FullAccessHostProcess { .. }
        | WorkspaceAction::Complete { .. }
        | WorkspaceAction::Continue
        | WorkspaceAction::Cancel
        | WorkspaceAction::Extension { .. }
        | WorkspaceAction::Unsupported { .. } => {
            unreachable!("only workspace actions are dispatched to this module")
        }
    }
}
