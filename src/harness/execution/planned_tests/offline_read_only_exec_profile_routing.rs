use super::{
    last_correctable_process_failure, process_test_verification,
    successful_test_follows_workspace_changes, ProcessTestVerificationStatus,
};
use crate::contracts::goal_turn::{GoalTurnResult, GoalTurnStopReason, WorkspaceObservation};
use crate::task_lifecycle::TurnOutcome;
use crate::{ProcessExecutionProfile, ProcessOutcome, ProcessResult};

fn result_for(
    profile: ProcessExecutionProfile,
    outcome: ProcessOutcome,
    stop_reason: GoalTurnStopReason,
) -> GoalTurnResult {
    let mut process = ProcessResult::empty(outcome);
    process.profile = profile;
    process.tests_ran = true;
    process.executed_tests = Some(1);
    let task_id = uuid::Uuid::new_v4();
    GoalTurnResult {
        task_id,
        turn_id: uuid::Uuid::new_v4(),
        read_result: String::new(),
        observations: vec![WorkspaceObservation::ProcessFinished { result: process }],
        actions_taken: 1,
        stop_reason,
        outcome: Some(match stop_reason {
            GoalTurnStopReason::ActionFailed => TurnOutcome::Failure {
                detail: "process failed".to_owned(),
            },
            _ => TurnOutcome::Success {
                result: "process finished".to_owned(),
            },
        }),
    }
}

#[test]
fn generic_process_failures_do_not_enter_cargo_correction_or_test_verification() {
    let generic_failure = result_for(
        ProcessExecutionProfile::OfflineReadOnlyExecV1,
        ProcessOutcome::Exited(1),
        GoalTurnStopReason::ActionFailed,
    );

    assert!(last_correctable_process_failure(&generic_failure).is_none());
    assert_eq!(
        process_test_verification(&generic_failure, false, None),
        ProcessTestVerificationStatus::NotRequested
    );
}

#[test]
fn only_fixed_cargo_results_supply_successful_test_evidence() {
    let generic_success = result_for(
        ProcessExecutionProfile::OfflineReadOnlyExecV1,
        ProcessOutcome::Exited(0),
        GoalTurnStopReason::ActionCompleted,
    );
    let cargo_success = result_for(
        ProcessExecutionProfile::OfflineCargoTest,
        ProcessOutcome::Exited(0),
        GoalTurnStopReason::ActionCompleted,
    );

    assert!(!successful_test_follows_workspace_changes(
        &generic_success,
        None
    ));
    assert!(successful_test_follows_workspace_changes(
        &cargo_success,
        None
    ));
    assert_eq!(
        process_test_verification(&generic_success, false, None),
        ProcessTestVerificationStatus::NotRequested
    );
    assert_eq!(
        process_test_verification(&cargo_success, false, None),
        ProcessTestVerificationStatus::Passed
    );
}
