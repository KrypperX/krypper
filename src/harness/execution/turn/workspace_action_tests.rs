use super::run_goal_turn_with_budget_and_extensions;
use crate::contracts::goal_turn::{
    BoundedDecisionSource, GoalTurnError, GoalTurnStopReason, WorkspaceAction, WorkspaceObservation,
};
use crate::task_lifecycle::{
    TaskSession, TaskState, TurnOutcome, TurnState, WorkspaceReadError, WorkspaceReplaceError,
    WorkspaceSearchLocation,
};
use crate::tools::permission_policy::PermissionMode;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use uuid::Uuid;

struct ScriptedDecisions {
    actions: VecDeque<WorkspaceAction>,
    expected_revision: Option<String>,
}

impl BoundedDecisionSource for ScriptedDecisions {
    fn choose_action(
        &mut self,
        _goal: &str,
        _observations: &[WorkspaceObservation],
    ) -> WorkspaceAction {
        self.actions
            .pop_front()
            .expect("scripted action is available")
    }

    fn expected_file_revision(&mut self, action: &WorkspaceAction) -> Option<String> {
        match action {
            WorkspaceAction::ReplaceText { .. } | WorkspaceAction::ApplyPatch { .. } => {
                self.expected_revision.clone()
            }
            _ => None,
        }
    }
}

fn running_turn(workspace: &Path) -> (TaskSession, Uuid, Uuid) {
    let mut session = TaskSession::new_in_workspace(workspace).expect("workspace session");
    let task_id = session.create_task("workspace action test").id();
    let task = session.get_task_mut(task_id).expect("task");
    task.transition(TaskState::Running).expect("running task");
    let turn_id = task.create_turn().expect("turn");
    task.transition_turn(turn_id, TurnState::Running)
        .expect("running turn");
    (session, task_id, turn_id)
}

fn decisions(actions: impl IntoIterator<Item = WorkspaceAction>) -> ScriptedDecisions {
    ScriptedDecisions {
        actions: actions.into_iter().collect(),
        expected_revision: None,
    }
}

struct CancellationAwareDecision {
    cancellation_seen: bool,
}

impl BoundedDecisionSource for CancellationAwareDecision {
    fn choose_action(
        &mut self,
        _goal: &str,
        _observations: &[WorkspaceObservation],
    ) -> WorkspaceAction {
        panic!("Harness should pass the task cancellation signal")
    }

    fn choose_action_with_cancellation(
        &mut self,
        _goal: &str,
        _observations: &[WorkspaceObservation],
        _guidance: Option<&str>,
        cancellation: Option<&AtomicBool>,
    ) -> WorkspaceAction {
        self.cancellation_seen = cancellation.is_some();
        cancellation
            .expect("task cancellation signal")
            .store(true, Ordering::SeqCst);
        WorkspaceAction::CreateFile {
            path: PathBuf::from("must-not-be-created.txt"),
            contents: "cancelled".to_owned(),
        }
    }
}

#[test]
fn cancellation_during_decision_prevents_the_returned_workspace_action() {
    let workspace = crate::test_support::TempDir::with_prefix("cancel-decision-before-dispatch-");
    let (mut session, task_id, turn_id) = running_turn(workspace.path());
    session
        .set_task_permission_mode(task_id, PermissionMode::Ask, false)
        .expect("task cancellation signal");
    let mut decisions = CancellationAwareDecision {
        cancellation_seen: false,
    };

    let result = run_goal_turn_with_budget_and_extensions(
        &mut session,
        task_id,
        turn_id,
        "cancel while selecting an action",
        1,
        &mut decisions,
        None,
    )
    .expect("cancelled turn result");

    assert!(decisions.cancellation_seen);
    assert_eq!(result.stop_reason(), GoalTurnStopReason::Cancelled);
    assert_eq!(result.outcome(), None);
    assert!(!workspace.path().join("must-not-be-created.txt").exists());
}

#[test]
fn workspace_file_actions_report_observations_and_apply_the_requested_effect() {
    let workspace = crate::test_support::TempDir::with_prefix("workspace-action-roundtrip-");
    let (mut session, task_id, turn_id) = running_turn(workspace.path());
    let path = PathBuf::from("note.txt");
    let mut decisions = decisions([
        WorkspaceAction::CreateFile {
            path: path.clone(),
            contents: "first version\n".to_owned(),
        },
        WorkspaceAction::ReadFile { path: path.clone() },
        WorkspaceAction::Complete {
            result: "file read".to_owned(),
        },
    ]);

    let result = run_goal_turn_with_budget_and_extensions(
        &mut session,
        task_id,
        turn_id,
        "create and read a workspace file",
        3,
        &mut decisions,
        None,
    )
    .expect("bounded turn");

    assert_eq!(result.stop_reason(), GoalTurnStopReason::Completed);
    assert_eq!(
        result.observations(),
        &[
            WorkspaceObservation::FileCreated {
                path: path.clone(),
                bytes_written: "first version\n".len(),
            },
            WorkspaceObservation::FileRead {
                path,
                contents: "first version\n".to_owned(),
            },
        ]
    );
    assert_eq!(
        fs::read_to_string(workspace.path().join("note.txt")).unwrap(),
        "first version\n"
    );
    assert_eq!(
        result.outcome(),
        Some(&TurnOutcome::Success {
            result: "file read".to_owned(),
        })
    );
}

#[test]
fn workspace_directory_range_and_search_actions_report_their_results() {
    let workspace = crate::test_support::TempDir::with_prefix("workspace-action-searches-");
    fs::create_dir_all(workspace.path().join("src/nested")).unwrap();
    fs::write(
        workspace.path().join("src/alpha.txt"),
        "first line\nneedle here\nthird line\n",
    )
    .unwrap();
    fs::write(
        workspace.path().join("src/nested/deep.txt"),
        "deep needle\n",
    )
    .unwrap();
    let (mut session, task_id, turn_id) = running_turn(workspace.path());
    let source_path = PathBuf::from("src/alpha.txt");
    let source_directory = PathBuf::from("src");
    let generated_directory = PathBuf::from("generated");
    let mut decisions = decisions([
        WorkspaceAction::ReadRange {
            path: source_path.clone(),
            start_line: 2,
            max_lines: 2,
        },
        WorkspaceAction::ListDirectory {
            path: source_directory.clone(),
        },
        WorkspaceAction::CreateDirectory {
            path: generated_directory.clone(),
        },
        WorkspaceAction::SearchText {
            directory: source_directory.clone(),
            query: "needle".to_owned(),
        },
        WorkspaceAction::SearchTreeText {
            directory: source_directory.clone(),
            query: "needle".to_owned(),
        },
        WorkspaceAction::Complete {
            result: "workspace inspected".to_owned(),
        },
    ]);

    let result = run_goal_turn_with_budget_and_extensions(
        &mut session,
        task_id,
        turn_id,
        "inspect workspace files",
        6,
        &mut decisions,
        None,
    )
    .expect("bounded turn");

    assert_eq!(result.stop_reason(), GoalTurnStopReason::Completed);
    assert_eq!(
        result.observations(),
        &[
            WorkspaceObservation::FileRangeRead {
                path: source_path,
                start_line: 2,
                end_line: 3,
                excerpt: "needle here\nthird line".to_owned(),
            },
            WorkspaceObservation::DirectoryListed {
                path: source_directory.clone(),
                entries: vec![OsString::from("alpha.txt"), OsString::from("nested")],
            },
            WorkspaceObservation::DirectoryCreated {
                path: generated_directory.clone(),
            },
            WorkspaceObservation::TextSearched {
                directory: source_directory.clone(),
                locations: vec![WorkspaceSearchLocation {
                    path: PathBuf::from("src/alpha.txt"),
                    line: 2,
                }],
            },
            WorkspaceObservation::TreeTextSearched {
                directory: source_directory,
                locations: vec![
                    WorkspaceSearchLocation {
                        path: PathBuf::from("src/alpha.txt"),
                        line: 2,
                    },
                    WorkspaceSearchLocation {
                        path: PathBuf::from("src/nested/deep.txt"),
                        line: 1,
                    },
                ],
            },
        ]
    );
    assert!(workspace.path().join("generated").is_dir());
}

#[test]
fn missing_workspace_file_keeps_its_typed_failure_observation() {
    let workspace = crate::test_support::TempDir::with_prefix("workspace-action-missing-read-");
    let (mut session, task_id, turn_id) = running_turn(workspace.path());
    let path = PathBuf::from("missing.txt");
    let mut decisions = decisions([WorkspaceAction::ReadFile { path: path.clone() }]);

    let result = run_goal_turn_with_budget_and_extensions(
        &mut session,
        task_id,
        turn_id,
        "read a missing workspace file",
        1,
        &mut decisions,
        None,
    )
    .expect("workspace read failure is an observed turn result");

    assert_eq!(result.stop_reason(), GoalTurnStopReason::ActionFailed);
    assert!(matches!(
        result.observations(),
        [WorkspaceObservation::ActionFailed {
            action: WorkspaceAction::ReadFile { path: failed_path },
            error: GoalTurnError::WorkspaceRead(WorkspaceReadError::File { .. }),
        }] if failed_path == &path
    ));
    assert!(matches!(
        result.outcome(),
        Some(TurnOutcome::Failure { .. })
    ));
}

#[test]
fn stale_expected_revision_prevents_workspace_text_replacement() {
    let workspace = crate::test_support::TempDir::with_prefix("workspace-action-stale-replace-");
    fs::write(workspace.path().join("note.txt"), "first version\n").unwrap();
    let (mut session, task_id, turn_id) = running_turn(workspace.path());
    let path = PathBuf::from("note.txt");
    let mut decisions = decisions([WorkspaceAction::ReplaceText {
        path: path.clone(),
        match_text: "first".to_owned(),
        replacement_text: "second".to_owned(),
    }]);
    decisions.expected_revision = Some("stale-revision".to_owned());

    let result = run_goal_turn_with_budget_and_extensions(
        &mut session,
        task_id,
        turn_id,
        "replace text using an old file revision",
        1,
        &mut decisions,
        None,
    )
    .expect("stale replacement is reported as an action failure");

    assert_eq!(result.stop_reason(), GoalTurnStopReason::ActionFailed);
    assert!(matches!(
        result.observations(),
        [WorkspaceObservation::TextReplacementFailed {
            path: failed_path,
            error: GoalTurnError::WorkspaceReplace(WorkspaceReplaceError::File { .. }),
        }] if failed_path == &path
    ));
    assert_eq!(
        fs::read_to_string(workspace.path().join("note.txt")).unwrap(),
        "first version\n"
    );
}

#[test]
fn stale_expected_revision_prevents_workspace_patch_application() {
    let workspace = crate::test_support::TempDir::with_prefix("workspace-action-stale-patch-");
    fs::write(workspace.path().join("note.txt"), "first version\n").unwrap();
    let (mut session, task_id, turn_id) = running_turn(workspace.path());
    let path = PathBuf::from("note.txt");
    let mut decisions = decisions([WorkspaceAction::ApplyPatch {
        path: path.clone(),
        patch: "--- a/note.txt\n+++ b/note.txt\n@@ -1 +1 @@\n-first version\n+second version\n"
            .to_owned(),
    }]);
    decisions.expected_revision = Some("stale-revision".to_owned());

    let result = run_goal_turn_with_budget_and_extensions(
        &mut session,
        task_id,
        turn_id,
        "apply a patch using an old file revision",
        1,
        &mut decisions,
        None,
    )
    .expect("stale patch is reported as an action failure");

    assert_eq!(result.stop_reason(), GoalTurnStopReason::ActionFailed);
    assert!(matches!(
        result.observations(),
        [WorkspaceObservation::PatchFailed {
            path: failed_path,
            error: GoalTurnError::WorkspaceReplace(WorkspaceReplaceError::File { .. }),
        }] if failed_path == &path
    ));
    assert_eq!(
        fs::read_to_string(workspace.path().join("note.txt")).unwrap(),
        "first version\n"
    );
}
