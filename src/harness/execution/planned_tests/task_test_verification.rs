use super::{task_test_verification, ProcessTestVerificationStatus};
use crate::task_lifecycle::{
    TaskSession, TaskState, TurnActivityAction, TurnActivitySummary, TurnOutcome, TurnState,
};

fn verification_status(activity: &[TurnActivitySummary]) -> Option<ProcessTestVerificationStatus> {
    let mut session = TaskSession::new();
    let task_id = session.create_task("check test verification history").id();
    let task = session.get_task_mut(task_id).expect("created task");
    task.transition(TaskState::Running).expect("start task");
    let turn_id = task.create_turn().expect("create turn");
    task.transition_turn(turn_id, TurnState::Running)
        .expect("start turn");
    session
        .complete_turn_with_activity(
            task_id,
            turn_id,
            TurnOutcome::Success {
                result: "recorded test history".to_owned(),
            },
            activity,
        )
        .expect("complete turn with activity");

    task_test_verification(&session, task_id, None)
}

fn verification_for(activity: &[TurnActivitySummary]) -> ProcessTestVerificationStatus {
    verification_status(activity).expect("test history is present")
}

fn record_test(
    activity: &mut Vec<TurnActivitySummary>,
    filter_hash: Option<[u8; 32]>,
    passed: bool,
    retry_any_filter: bool,
) {
    activity.push(TurnActivitySummary::ProcessFinished {
        succeeded: passed,
        output_bytes: 0,
    });
    activity.push(TurnActivitySummary::OfflineCargoTestFinished {
        filter_hash,
        passed,
        retry_any_filter,
    });
}

#[cfg(unix)]
#[test]
fn restored_checkpoint_requires_fresh_test_evidence_without_forgetting_failed_filters() {
    let workspace = crate::test_support::TempDir::new();
    let mut session = TaskSession::new_in_workspace(workspace.path()).unwrap();
    let task_id = session.create_task("work across two invocations").id();
    session
        .get_task_mut(task_id)
        .unwrap()
        .transition(TaskState::Running)
        .unwrap();

    fn record_turn(
        session: &mut TaskSession,
        task_id: uuid::Uuid,
        activity: &[TurnActivitySummary],
    ) {
        let task = session.get_task_mut(task_id).unwrap();
        let turn_id = task.create_turn().unwrap();
        task.transition_turn(turn_id, TurnState::Running).unwrap();
        session
            .complete_turn_with_activity(
                task_id,
                turn_id,
                TurnOutcome::Success {
                    result: "recorded".to_owned(),
                },
                activity,
            )
            .unwrap();
    }

    let filter = [2; 32];
    let mut activity = Vec::new();
    record_test(&mut activity, Some(filter), false, false);
    record_test(&mut activity, Some(filter), true, false);
    record_turn(&mut session, task_id, &activity);
    assert_eq!(
        task_test_verification(&session, task_id, None),
        Some(ProcessTestVerificationStatus::Passed)
    );
    let checkpoint = session.export_checkpoint().unwrap();
    std::fs::write(workspace.path().join("externally-edited.rs"), "changed").unwrap();

    let mut resumed =
        TaskSession::restore_checkpoint_in_workspace(&checkpoint, workspace.path()).unwrap();
    assert_eq!(
        task_test_verification(&resumed, task_id, None),
        Some(ProcessTestVerificationStatus::Failed)
    );
    activity.clear();
    record_test(&mut activity, Some([3; 32]), true, false);
    record_turn(&mut resumed, task_id, &activity);
    assert_eq!(
        task_test_verification(&resumed, task_id, None),
        Some(ProcessTestVerificationStatus::Failed)
    );
    activity.clear();
    record_test(&mut activity, Some(filter), true, false);
    record_turn(&mut resumed, task_id, &activity);
    assert_eq!(
        task_test_verification(&resumed, task_id, None),
        Some(ProcessTestVerificationStatus::Passed)
    );
}

#[test]
fn all_failed_filters_must_be_rerun_or_covered_by_a_full_suite() {
    let filter_b = [2; 32];
    let filter_c = [3; 32];
    let mut activity = Vec::new();
    record_test(&mut activity, Some(filter_b), false, false);
    activity.push(TurnActivitySummary::TextReplaced { bytes_written: 10 });
    record_test(&mut activity, Some(filter_c), false, false);
    record_test(&mut activity, Some(filter_c), true, false);

    assert_eq!(
        verification_for(&activity),
        ProcessTestVerificationStatus::Failed,
        "passing C must not clear the outstanding failure from B"
    );

    record_test(&mut activity, Some(filter_b), true, false);
    assert_eq!(
        verification_for(&activity),
        ProcessTestVerificationStatus::Passed,
        "matching passes for both failed filters should clear both obligations"
    );
}

#[test]
fn passing_filter_evidence_expires_after_a_later_workspace_change() {
    let mut activity = Vec::new();
    record_test(&mut activity, Some([2; 32]), false, false);
    record_test(&mut activity, Some([2; 32]), true, false);
    activity.push(TurnActivitySummary::TextReplaced { bytes_written: 12 });
    record_test(&mut activity, Some([3; 32]), true, false);

    assert_eq!(
        verification_for(&activity),
        ProcessTestVerificationStatus::Failed,
        "a passing unrelated filter after an edit cannot revive stale B evidence"
    );

    record_test(&mut activity, Some([2; 32]), true, false);
    assert_eq!(
        verification_for(&activity),
        ProcessTestVerificationStatus::Passed,
        "rerunning B after the edit should refresh its evidence"
    );
}

#[test]
fn no_tests_matched_retry_cannot_weaken_an_outstanding_filter() {
    let filter_b = [2; 32];
    let mut activity = Vec::new();
    record_test(&mut activity, Some(filter_b), false, false);
    activity.push(TurnActivitySummary::OfflineCargoTestFinished {
        filter_hash: Some([3; 32]),
        passed: false,
        retry_any_filter: true,
    });
    record_test(&mut activity, Some([4; 32]), true, false);

    assert_eq!(
        verification_for(&activity),
        ProcessTestVerificationStatus::Failed,
        "a different passing filter may satisfy NoTestsMatched but not filter B"
    );
}

#[test]
fn filtered_reruns_cannot_weaken_legacy_full_suite_requirement() {
    let mut activity = vec![TurnActivitySummary::ProcessFinished {
        succeeded: true,
        output_bytes: 0,
    }];
    record_test(&mut activity, Some([3; 32]), false, false);
    record_test(&mut activity, Some([3; 32]), true, false);

    assert_eq!(
        verification_for(&activity),
        ProcessTestVerificationStatus::Failed,
        "legacy process evidence requires a fresh full-suite pass"
    );

    record_test(&mut activity, None, true, false);
    assert_eq!(
        verification_for(&activity),
        ProcessTestVerificationStatus::Passed
    );

    activity.push(TurnActivitySummary::TextReplaced { bytes_written: 9 });
    record_test(&mut activity, Some([3; 32]), true, false);
    assert_eq!(
        verification_for(&activity),
        ProcessTestVerificationStatus::Failed,
        "filtered evidence after an edit cannot replace the legacy full-suite proof"
    );

    record_test(&mut activity, None, true, false);
    assert_eq!(
        verification_for(&activity),
        ProcessTestVerificationStatus::Passed
    );
}

#[test]
fn offline_read_only_execution_does_not_create_cargo_test_evidence() {
    let activity = [TurnActivitySummary::OfflineReadOnlyExecFinished {
        succeeded: true,
        output_bytes: 12,
    }];

    assert_eq!(verification_status(&activity), None);

    let failed = [TurnActivitySummary::ActionFailed {
        action: TurnActivityAction::OfflineReadOnlyExec,
    }];
    assert_eq!(verification_status(&failed), None);
}

#[test]
fn failed_test_action_keeps_full_suite_requirement_after_filter_summary() {
    let mut activity = vec![TurnActivitySummary::ActionFailed {
        action: TurnActivityAction::OfflineCargoTest,
    }];
    activity.push(TurnActivitySummary::OfflineCargoTestFinished {
        filter_hash: Some([2; 32]),
        passed: false,
        retry_any_filter: false,
    });
    record_test(&mut activity, Some([2; 32]), true, false);

    assert_eq!(
        verification_for(&activity),
        ProcessTestVerificationStatus::Failed,
        "detailed filter metadata must not overwrite the conservative action failure"
    );

    record_test(&mut activity, None, true, false);
    assert_eq!(
        verification_for(&activity),
        ProcessTestVerificationStatus::Passed
    );
}
