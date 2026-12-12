use rejentt::harness::execution::{
    run_goal_turn_with_process_failure_correction, GoalTurnStopReason,
    ProcessFailureCorrectionError, ProcessFailureCorrectionResult, WorkspaceAction,
    WorkspaceObservation,
};
use rejentt::harness::verification::{
    CompletionCheckEvidence, CompletionCheckEvidenceStatus, CompletionEvidenceSource,
    RequiredCompletionCheck,
};
use rejentt::task_lifecycle::{TaskSession, TaskState, TurnState};
use rejentt::WorkspacePlanError;
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[path = "../src/test_support.rs"]
mod test_support;

struct TempWorkspace {
    _root: test_support::TempDir,
    workspace: PathBuf,
}

impl TempWorkspace {
    fn new() -> Self {
        let root = test_support::TempDir::with_prefix("rejentt-process-failure-correction-");
        let workspace = root.path().join("workspace");
        fs::create_dir_all(&workspace).expect("create fixture workspace");
        Self {
            _root: root,
            workspace,
        }
    }
}

fn running_turn(workspace: &Path) -> (TaskSession, Uuid, Uuid) {
    let mut session = TaskSession::new_in_workspace(workspace).expect("bind fixture workspace");
    let task_id = session.create_task("fixture task").id();
    let task = session.get_task_mut(task_id).expect("created task");
    task.transition(TaskState::Running).expect("start task");
    let turn_id = task.create_turn().expect("create turn");
    task.transition_turn(turn_id, TurnState::Running)
        .expect("start turn");
    (session, task_id, turn_id)
}

#[test]
fn process_failure_correction_types_are_available_through_execution_facade() {
    let workspace = TempWorkspace::new();
    let (mut session, task_id, turn_id) = running_turn(&workspace.workspace);
    let mut decisions = |_: &str, _: &[WorkspaceObservation]| WorkspaceAction::Complete {
        result: "fixture complete".to_owned(),
    };

    let result: Result<ProcessFailureCorrectionResult, ProcessFailureCorrectionError> =
        run_goal_turn_with_process_failure_correction(
            &mut session,
            task_id,
            turn_id,
            "fixture task",
            4,
            &[RequiredCompletionCheck {
                id: "fixture_complete".to_owned(),
                description: "The fixture turn completes".to_owned(),
            }],
            |_, _| {
                vec![CompletionCheckEvidence {
                    check_id: "fixture_complete".to_owned(),
                    status: CompletionCheckEvidenceStatus::Passed,
                    source: CompletionEvidenceSource::DeterministicLocalCheck,
                    summary: "fixture turn completed".to_owned(),
                }]
            },
            |_, _, _, _, _, _, _| Err(WorkspacePlanError::InvalidResponse),
            &mut decisions,
        );
    let result = result.expect("run process failure correction flow");

    assert!(result.correction_result().is_none());
    assert_eq!(result.final_stop_reason(), GoalTurnStopReason::Completed);
    assert_eq!(
        session.get_task(task_id).expect("task").state(),
        TaskState::Succeeded
    );
}
