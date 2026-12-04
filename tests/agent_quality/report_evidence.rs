//! Deterministic workspace-report evidence, separate from the pinned benchmark runs.

use crate::agent_quality::support::TempRoot;
use krypper::agent_loop::{
    run_goal_turn_with_budget, GoalTurnStopReason, WorkspaceAction, WorkspaceObservation,
};
use krypper::harness::verification::{
    reconcile_task_state_with_checks, CompletionCheckEvidence, CompletionCheckEvidenceStatus,
    CompletionEvidenceSource, CompletionVerificationStatus, RequiredCompletionCheck,
};
use krypper::task_lifecycle::{TaskSession, TaskState, TurnState};
use std::fs;
use std::path::Path;

#[test]
fn independent_readback_distinguishes_current_and_stale_report_facts() {
    for (north, south, expected, stale) in [(3, 4, 7, false), (2, 9, 11, false), (2, 9, 11, true)] {
        let root = TempRoot::new("inventory-report").unwrap();
        let north_source = format!("{north}\nprivate-source-note-north\n");
        let south_source = format!("{south}\nprivate-source-note-south\n");
        fs::write(root.path().join("north.txt"), &north_source).unwrap();
        fs::write(root.path().join("south.txt"), &south_source).unwrap();

        let goal = "Report the combined count from the two workspace files";
        let mut session = TaskSession::new_in_workspace(root.path()).unwrap();
        let task = session.create_task(goal);
        let task_id = task.id();
        task.transition(TaskState::Running).unwrap();
        let turn_id = task.create_turn().unwrap();
        task.transition_turn(turn_id, TurnState::Running).unwrap();

        let mut decisions = |_: &str, observations: &[WorkspaceObservation]| match observations {
            [] => WorkspaceAction::ReadFile {
                path: "north.txt".into(),
            },
            [WorkspaceObservation::FileRead { path, .. }] if path == Path::new("north.txt") => {
                WorkspaceAction::ReadFile {
                    path: "south.txt".into(),
                }
            }
            [WorkspaceObservation::FileRead {
                path: a,
                contents: x,
            }, WorkspaceObservation::FileRead {
                path: b,
                contents: y,
            }] if a == Path::new("north.txt") && b == Path::new("south.txt") => {
                let count = |input: &str| input.lines().next().unwrap().parse::<u32>().unwrap();
                let reported = if stale { 7 } else { count(x) + count(y) };
                WorkspaceAction::CreateFile {
                    path: "report.txt".into(),
                    contents: format!("Total items: {reported}\n"),
                }
            }
            [WorkspaceObservation::FileRead { .. }, WorkspaceObservation::FileRead { .. }, WorkspaceObservation::FileCreated { .. }] => {
                WorkspaceAction::Complete {
                    result: "Report ready".into(),
                }
            }
            other => panic!("unexpected observation sequence: {other:?}"),
        };
        let result =
            run_goal_turn_with_budget(&mut session, task_id, turn_id, goal, 4, &mut decisions)
                .unwrap();
        assert_eq!(result.stop_reason(), GoalTurnStopReason::Completed);
        assert_eq!(result.actions_taken(), 4);

        // Independent expected values come from the cases, never from the
        // scripted producer or its success claim.
        let report = fs::read_to_string(root.path().join("report.txt")).unwrap();
        assert!(!report.contains("private-source-note"));
        assert_eq!(
            fs::read_to_string(root.path().join("north.txt")).unwrap(),
            north_source
        );
        assert_eq!(
            fs::read_to_string(root.path().join("south.txt")).unwrap(),
            south_source
        );
        let passed = report == format!("Total items: {expected}\n");
        assert_eq!(passed, !stale);
        let verification = reconcile_task_state_with_checks(
            &mut session,
            task_id,
            result.stop_reason(),
            &[RequiredCompletionCheck {
                id: "report_total".into(),
                description: "Report matches the independently known total".into(),
            }],
            &[CompletionCheckEvidence {
                check_id: "report_total".into(),
                status: if passed {
                    CompletionCheckEvidenceStatus::Passed
                } else {
                    CompletionCheckEvidenceStatus::Failed
                },
                source: CompletionEvidenceSource::DeterministicLocalCheck,
                summary: "Compared report bytes against the expected fixture facts".into(),
            }],
        )
        .unwrap();
        let (expected_verification, expected_state) = if stale {
            (CompletionVerificationStatus::Failed, TaskState::Failed)
        } else {
            (CompletionVerificationStatus::Passed, TaskState::Succeeded)
        };
        assert_eq!(verification.status, expected_verification);
        let task = session.get_task(task_id).unwrap();
        assert_eq!(task.state(), expected_state);
        assert!(!format!("{:?}", task.activity_history()).contains("private-source-note"));
    }
}

#[test]
fn partial_report_evidence_stays_unknown_despite_completed_turn() {
    let root = TempRoot::new("partial-inventory-report").unwrap();
    let source = root.path().join("north.txt");
    fs::write(&source, "3\n").unwrap();

    let goal = "Write a report from both input files";
    let mut session = TaskSession::new_in_workspace(root.path()).unwrap();
    let task = session.create_task(goal);
    let task_id = task.id();
    task.transition(TaskState::Running).unwrap();
    let turn_id = task.create_turn().unwrap();
    task.transition_turn(turn_id, TurnState::Running).unwrap();

    let mut decisions = |_: &str, observations: &[WorkspaceObservation]| match observations {
        [] => WorkspaceAction::ReadFile {
            path: "north.txt".into(),
        },
        [WorkspaceObservation::FileRead { .. }] => WorkspaceAction::Complete {
            result: "Report ready".into(),
        },
        _ => panic!("the fixture only reads one input before claiming completion"),
    };
    let result =
        run_goal_turn_with_budget(&mut session, task_id, turn_id, goal, 2, &mut decisions).unwrap();
    assert_eq!(result.stop_reason(), GoalTurnStopReason::Completed);
    assert_eq!(fs::read_to_string(source).unwrap(), "3\n");
    assert!(!root.path().join("report.txt").exists());

    let verification = reconcile_task_state_with_checks(
        &mut session,
        task_id,
        result.stop_reason(),
        &[
            RequiredCompletionCheck {
                id: "source_preserved".into(),
                description: "Existing source is unchanged".into(),
            },
            RequiredCompletionCheck {
                id: "report_total".into(),
                description: "Both facts are available and the report matches their total".into(),
            },
        ],
        &[CompletionCheckEvidence {
            check_id: "source_preserved".into(),
            status: CompletionCheckEvidenceStatus::Passed,
            source: CompletionEvidenceSource::DeterministicLocalCheck,
            summary: "Read back the original source".into(),
        }],
    )
    .unwrap();
    assert_eq!(verification.status, CompletionVerificationStatus::Unknown);
    assert_eq!(
        verification.checks[0].status,
        CompletionVerificationStatus::Passed
    );
    assert_eq!(
        verification.checks[1].status,
        CompletionVerificationStatus::Unknown
    );
    assert_eq!(
        session.get_task(task_id).unwrap().state(),
        TaskState::Failed
    );
}
