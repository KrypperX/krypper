use super::{
    finish_completion_without_correction, run_goal_turn_with_process_failure_correction,
    PlanDecisionSource, ProcessTestVerificationStatus,
};
use crate::brain::{WorkspacePlan, WorkspacePlanError};
use crate::contracts::goal_turn::DecisionSelection;
use crate::contracts::tool_call_id::ToolCallId;
use crate::harness::execution::{
    BoundedDecisionSource, GoalTurnStopReason, WorkspaceAction, WorkspaceObservation,
};
use crate::harness::verification::{
    verify_completion_checks, CompletionCheckEvidence, CompletionCheckEvidenceStatus,
    CompletionEvidenceSource, CompletionVerificationStatus, RequiredCompletionCheck,
};
use crate::task_lifecycle::{TaskSession, TaskState, TurnState};
use crate::{OfflineCargoPolicy, ProcessOutcome, ProcessResource, ProcessResult};
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

const GOAL: &str = "correct one focused offline test failure";
const FILTER: &str = "focused_test";

struct TempWorkspace {
    root: PathBuf,
    _directory: crate::test_support::TempDir,
    workspace: PathBuf,
}

impl TempWorkspace {
    fn new() -> Self {
        let root = crate::test_support::TempDir::with_prefix("rejentt-process-correction-");
        let workspace = root.path().join("workspace");
        fs::create_dir_all(&workspace).expect("create fixture workspace");
        Self {
            root: root.path().to_path_buf(),
            _directory: root,
            workspace: workspace.to_path_buf(),
        }
    }
}

struct ScriptedDecisions(VecDeque<WorkspaceAction>);

impl BoundedDecisionSource for ScriptedDecisions {
    fn choose_action(
        &mut self,
        _goal: &str,
        _observations: &[WorkspaceObservation],
    ) -> WorkspaceAction {
        self.0.pop_front().expect("scripted decision is available")
    }
}

fn process_result(
    outcome: ProcessOutcome,
    stdout: &str,
    stderr: &str,
    test_filter: Option<&str>,
    tests_ran: bool,
    executed_tests: Option<usize>,
) -> ProcessResult {
    ProcessResult {
        run_id: Uuid::new_v4(),
        outcome,
        profile: crate::ProcessExecutionProfile::OfflineCargoTest,
        stdout: stdout.to_owned(),
        stderr: stderr.to_owned(),
        truncated: false,
        diagnostic: None,
        cleanup_confirmed: true,
        test_filter: test_filter.map(str::to_owned),
        tests_ran,
        executed_tests,
        elapsed_ms: 0,
        output_bytes: stdout.len().saturating_add(stderr.len()),
        output_limit: 0,
        resource_events: Vec::new(),
        memory_event_evidence: None,
        recovery_hold: false,
        sandbox_evidence: None,
    }
}

fn running_session(
    workspace: &Path,
    results: impl IntoIterator<Item = ProcessResult>,
) -> (TaskSession, Uuid, Uuid) {
    let toolchain = workspace.parent().expect("fixture root").join("toolchain");
    let registry = workspace.parent().expect("fixture root").join("registry");
    fs::create_dir_all(toolchain.join("bin")).expect("create fixture toolchain");
    fs::create_dir_all(&registry).expect("create fixture registry");
    for binary in ["cargo", "rustc"] {
        fs::write(toolchain.join("bin").join(binary), b"\x7fELF")
            .expect("write inert toolchain header");
    }

    let mut session = TaskSession::new_in_workspace(workspace).expect("bind workspace");
    let created_task_id = session.create_task(GOAL).id();
    session
        .authorize_offline_cargo_tests(
            created_task_id,
            OfflineCargoPolicy::new(&toolchain, &registry).expect("fixture policy"),
        )
        .expect("grant task test authority");
    session.queue_offline_cargo_results_for_test(created_task_id, results);

    let task = session.get_task_mut(created_task_id).expect("created task");
    task.transition(TaskState::Running).expect("start task");
    let turn_id = task.create_turn().expect("create first turn");
    task.transition_turn(turn_id, TurnState::Running)
        .expect("start first turn");
    (session, created_task_id, turn_id)
}

fn focused_test_action() -> WorkspaceAction {
    WorkspaceAction::OfflineCargoTest {
        test_filter: Some(FILTER.to_owned()),
    }
}

fn required_check() -> RequiredCompletionCheck {
    RequiredCompletionCheck {
        id: "correction_file_exists".to_owned(),
        description: "the registered correction created its fixture file".to_owned(),
    }
}

#[test]
fn planned_operation_selection_preserves_its_provider_call_id() {
    let plan = WorkspacePlan::try_from_selections(
        vec![DecisionSelection {
            action: WorkspaceAction::ReadFile {
                path: PathBuf::from("README.md"),
            },
            tool_call_id: Some(ToolCallId::parse("planned-operation-call").unwrap()),
        }],
        1,
    )
    .expect("valid planned read");
    let mut control_source = ScriptedDecisions(VecDeque::from([WorkspaceAction::Continue]));
    let mut source = PlanDecisionSource {
        operations: plan.into_selections().into_iter(),
        expected_revisions: vec![None].into_iter(),
        pending_revision: None,
        control_source: &mut control_source,
    };

    let selection = source.choose_action_with_metadata("goal", &[], None, None);

    assert_eq!(
        selection.action,
        WorkspaceAction::ReadFile {
            path: PathBuf::from("README.md")
        }
    );
    assert_eq!(
        selection.tool_call_id.as_ref().map(ToolCallId::as_str),
        Some("planned-operation-call")
    );
}

fn evidence_for_correction_file(
    workspace: &Path,
    result: &crate::harness::execution::GoalTurnResult,
) -> Vec<CompletionCheckEvidence> {
    let passed = result.stop_reason() == GoalTurnStopReason::Completed
        && workspace.join("correction.txt").is_file();
    vec![CompletionCheckEvidence {
        check_id: "correction_file_exists".to_owned(),
        status: if passed {
            CompletionCheckEvidenceStatus::Passed
        } else {
            CompletionCheckEvidenceStatus::Failed
        },
        source: CompletionEvidenceSource::DeterministicLocalCheck,
        summary: if passed {
            "correction.txt exists after a completed turn".to_owned()
        } else {
            "the completed correction file check did not pass".to_owned()
        },
    }]
}

fn correction_plan(
    remaining_actions: usize,
    filter: &str,
) -> Result<WorkspacePlan, WorkspacePlanError> {
    WorkspacePlan::try_from_actions(
        vec![
            WorkspaceAction::CreateFile {
                path: PathBuf::from("correction.txt"),
                contents: "registered correction".to_owned(),
            },
            WorkspaceAction::OfflineCargoTest {
                test_filter: Some(filter.to_owned()),
            },
        ],
        remaining_actions,
    )
}

#[test]
fn failed_test_can_be_corrected_once_and_later_pass_within_the_same_task() {
    let fixture = TempWorkspace::new();
    let outside = fixture.root.join("outside-canary.txt");
    fs::write(&outside, "unchanged outside canary").expect("write canary");
    let first_failure = process_result(
        ProcessOutcome::Exited(101),
        "running 1 test\n",
        "test focused_test ... FAILED\n",
        Some(FILTER),
        true,
        Some(1),
    );
    let later_pass = process_result(
        ProcessOutcome::Exited(0),
        "running 1 test\ntest focused_test ... ok\n",
        "",
        Some(FILTER),
        true,
        Some(1),
    );
    let (mut session, task_id, turn_id) =
        running_session(&fixture.workspace, [first_failure, later_pass]);
    let mut decisions = ScriptedDecisions(VecDeque::from([
        WorkspaceAction::OfflineCargoTest {
            test_filter: Some(FILTER.to_owned()),
        },
        WorkspaceAction::Complete {
            result: "corrected test passed".to_owned(),
        },
    ]));
    let mut planner_calls = 0;
    let mut check_calls = 0;

    let result = run_goal_turn_with_process_failure_correction(
        &mut session,
        task_id,
        turn_id,
        GOAL,
        5,
        &[required_check()],
        |_, turn_result| {
            check_calls += 1;
            evidence_for_correction_file(&fixture.workspace, turn_result)
        },
        |_, _session, prior, failure, _checks, _goal, remaining| {
            planner_calls += 1;
            assert_eq!(prior.stop_reason(), GoalTurnStopReason::ActionFailed);
            assert!(matches!(
                prior.observations(),
                [WorkspaceObservation::ProcessFinished { result }]
                    if result == failure
                        && result.outcome == ProcessOutcome::Exited(101)
                        && !result.succeeded()
                        && result.stderr.contains("focused_test ... FAILED")
            ));
            assert_eq!(remaining, 4);
            correction_plan(remaining, FILTER)
        },
        &mut decisions,
    )
    .expect("run bounded process correction");

    let correction = result.correction_result().expect("one correction ran");
    assert_eq!(planner_calls, 1);
    assert_eq!(check_calls, 1);
    assert_eq!(
        result.initial_result().stop_reason(),
        GoalTurnStopReason::ActionFailed
    );
    assert!(matches!(
        result.initial_result().observations(),
        [WorkspaceObservation::ProcessFinished { result }]
            if result.outcome == ProcessOutcome::Exited(101) && !result.succeeded()
    ));
    assert_eq!(correction.stop_reason(), GoalTurnStopReason::Completed);
    assert_eq!(correction.task_id(), task_id);
    assert_ne!(correction.turn_id(), turn_id);
    assert_eq!(correction.actions_taken(), 3);
    assert!(result.initial_result().actions_taken() + correction.actions_taken() <= 5);
    assert_eq!(
        result.test_verification(),
        ProcessTestVerificationStatus::Passed
    );
    assert_eq!(
        result.final_verification().status,
        CompletionVerificationStatus::Passed
    );
    assert_eq!(
        session.get_task(task_id).expect("task").state(),
        TaskState::Succeeded
    );
    assert_eq!(
        session.offline_cargo_filters_for_test(task_id),
        [Some(FILTER.to_owned()), Some(FILTER.to_owned())]
    );
    assert_eq!(
        fs::read_to_string(&outside).expect("read canary"),
        "unchanged outside canary"
    );
}

#[test]
fn passing_test_before_final_workspace_edit_fails_no_correction_completion() {
    let fixture = TempWorkspace::new();
    let passed_test = process_result(
        ProcessOutcome::Exited(0),
        "running 1 test\ntest focused_test ... ok\n",
        "",
        Some(FILTER),
        true,
        Some(1),
    );
    let (mut session, task_id, turn_id) = running_session(&fixture.workspace, [passed_test]);
    let mut decisions = ScriptedDecisions(VecDeque::from([
        focused_test_action(),
        WorkspaceAction::CreateFile {
            path: PathBuf::from("correction.txt"),
            contents: "written after the test".to_owned(),
        },
        WorkspaceAction::Complete {
            result: "finish after writing the file".to_owned(),
        },
    ]));
    let initial_result = crate::harness::execution::run_goal_turn_with_budget(
        &mut session,
        task_id,
        turn_id,
        GOAL,
        3,
        &mut decisions,
    )
    .expect("run test then final workspace edit");
    let required_checks = [required_check()];
    let evidence = evidence_for_correction_file(&fixture.workspace, &initial_result);
    assert_eq!(
        verify_completion_checks(&required_checks, &evidence).status,
        CompletionVerificationStatus::Passed
    );
    let initial_verification = verify_completion_checks(&required_checks, &evidence);

    let result = finish_completion_without_correction(
        &mut session,
        task_id,
        initial_result,
        initial_verification,
        &required_checks,
        &evidence,
    )
    .expect("reconcile test evidence without correction");

    assert_eq!(
        result.test_verification(),
        Some(ProcessTestVerificationStatus::Failed)
    );
    assert_eq!(result.final_stop_reason(), GoalTurnStopReason::ActionFailed);
    assert_eq!(
        result.final_verification().status,
        CompletionVerificationStatus::Passed
    );
    assert_eq!(
        session.get_task(task_id).expect("task").state(),
        TaskState::Failed
    );
}

#[test]
fn incomplete_turn_with_test_evidence_remains_resumable() {
    let fixture = TempWorkspace::new();
    let passed_test = process_result(
        ProcessOutcome::Exited(0),
        "running 1 test\ntest focused_test ... ok\n",
        "",
        Some(FILTER),
        true,
        Some(1),
    );
    let (mut session, task_id, turn_id) = running_session(&fixture.workspace, [passed_test]);
    let mut decisions = ScriptedDecisions(VecDeque::from([
        focused_test_action(),
        WorkspaceAction::Continue,
    ]));
    let initial_result = crate::harness::execution::run_goal_turn_with_budget(
        &mut session,
        task_id,
        turn_id,
        GOAL,
        3,
        &mut decisions,
    )
    .expect("stop the turn as resumable");
    assert_eq!(initial_result.stop_reason(), GoalTurnStopReason::Continued);
    let required_checks = [required_check()];
    let initial_verification = verify_completion_checks(&required_checks, &[]);

    let result = finish_completion_without_correction(
        &mut session,
        task_id,
        initial_result,
        initial_verification,
        &required_checks,
        &[],
    )
    .expect("keep incomplete task resumable");

    assert_eq!(
        result.test_verification(),
        Some(ProcessTestVerificationStatus::Failed)
    );
    assert_eq!(result.final_stop_reason(), GoalTurnStopReason::Continued);
    assert_eq!(
        session.get_task(task_id).expect("task").state(),
        TaskState::Running
    );
}

#[test]
fn correction_must_rerun_failed_filter_or_full_suite() {
    let fixture = TempWorkspace::new();
    let first_failure = process_result(
        ProcessOutcome::Exited(101),
        "running 1 test\ntest focused_test ... FAILED\n",
        "",
        Some(FILTER),
        true,
        Some(1),
    );
    let unrelated_pass = process_result(
        ProcessOutcome::Exited(0),
        "running 1 test\ntest unrelated_test ... ok\n",
        "",
        Some("unrelated_test"),
        true,
        Some(1),
    );
    let (mut session, task_id, turn_id) =
        running_session(&fixture.workspace, [first_failure, unrelated_pass]);
    let mut decisions = ScriptedDecisions(VecDeque::from([
        focused_test_action(),
        WorkspaceAction::Complete {
            result: "an unrelated test passed".to_owned(),
        },
    ]));

    let result = run_goal_turn_with_process_failure_correction(
        &mut session,
        task_id,
        turn_id,
        GOAL,
        5,
        &[required_check()],
        |_, turn_result| evidence_for_correction_file(&fixture.workspace, turn_result),
        |_, _, _, failure, _, _, remaining| {
            assert_eq!(failure.test_filter.as_deref(), Some(FILTER));
            WorkspacePlan::try_from_actions(
                vec![
                    WorkspaceAction::CreateFile {
                        path: PathBuf::from("correction.txt"),
                        contents: "created before the unrelated test".to_owned(),
                    },
                    WorkspaceAction::OfflineCargoTest {
                        test_filter: Some("unrelated_test".to_owned()),
                    },
                ],
                remaining,
            )
        },
        &mut decisions,
    )
    .expect("record a correction that ran the wrong test filter");

    assert_eq!(
        result.test_verification(),
        ProcessTestVerificationStatus::Failed
    );
    assert_eq!(result.final_stop_reason(), GoalTurnStopReason::ActionFailed);
    assert_eq!(
        session.get_task(task_id).expect("task").state(),
        TaskState::Failed
    );
}

#[test]
fn zero_match_can_trigger_one_correction_with_a_new_authorized_filter() {
    let fixture = TempWorkspace::new();
    let zero_match = process_result(
        ProcessOutcome::NoTestsMatched,
        "running 0 tests\n",
        "test filter executed no tests\n",
        Some("missing_test"),
        false,
        Some(0),
    );
    let later_pass = process_result(
        ProcessOutcome::Exited(0),
        "running 1 test\ntest focused_test ... ok\n",
        "",
        Some(FILTER),
        true,
        Some(1),
    );
    let (mut session, task_id, turn_id) =
        running_session(&fixture.workspace, [zero_match, later_pass]);
    let mut decisions = ScriptedDecisions(VecDeque::from([
        WorkspaceAction::OfflineCargoTest {
            test_filter: Some("missing_test".to_owned()),
        },
        WorkspaceAction::Complete {
            result: "corrected focused test passed".to_owned(),
        },
    ]));
    let mut planner_calls = 0;

    let result = run_goal_turn_with_process_failure_correction(
        &mut session,
        task_id,
        turn_id,
        GOAL,
        5,
        &[required_check()],
        |_, turn_result| evidence_for_correction_file(&fixture.workspace, turn_result),
        |_, _, prior, failure, _, _, remaining| {
            planner_calls += 1;
            assert_eq!(prior.stop_reason(), GoalTurnStopReason::ActionFailed);
            assert!(matches!(
                prior.observations(),
                [WorkspaceObservation::ProcessFinished { result }]
                    if result == failure
                        && result.outcome == ProcessOutcome::NoTestsMatched
                        && result.test_filter.as_deref() == Some("missing_test")
                        && !result.tests_ran
                        && result.executed_tests == Some(0)
            ));
            correction_plan(remaining, FILTER)
        },
        &mut decisions,
    )
    .expect("run correction after a typed zero-match result");

    assert_eq!(planner_calls, 1);
    assert_eq!(
        result.test_verification(),
        ProcessTestVerificationStatus::Passed
    );
    assert_eq!(
        session.offline_cargo_filters_for_test(task_id),
        [Some("missing_test".to_owned()), Some(FILTER.to_owned())]
    );
    assert_eq!(
        session.get_task(task_id).expect("task").state(),
        TaskState::Succeeded
    );
}

#[test]
fn a_failed_or_zero_match_correction_does_not_pass_or_start_another_cycle() {
    for correction_result in [
        process_result(
            ProcessOutcome::Exited(101),
            "running 1 test\n",
            "test focused_test ... FAILED\n",
            Some(FILTER),
            true,
            Some(1),
        ),
        process_result(
            ProcessOutcome::NoTestsMatched,
            "running 0 tests\n",
            "test filter executed no tests\n",
            Some(FILTER),
            false,
            Some(0),
        ),
    ] {
        let fixture = TempWorkspace::new();
        let first_failure = process_result(
            ProcessOutcome::Exited(101),
            "running 1 test\n",
            "test focused_test ... FAILED\n",
            Some(FILTER),
            true,
            Some(1),
        );
        let (mut session, task_id, turn_id) =
            running_session(&fixture.workspace, [first_failure, correction_result]);
        let mut decisions = ScriptedDecisions(VecDeque::from([
            focused_test_action(),
            WorkspaceAction::Complete {
                result: "must not be requested after a failed correction test".to_owned(),
            },
        ]));
        let mut planner_calls = 0;

        let result = run_goal_turn_with_process_failure_correction(
            &mut session,
            task_id,
            turn_id,
            GOAL,
            5,
            &[required_check()],
            |_, turn_result| evidence_for_correction_file(&fixture.workspace, turn_result),
            |_, _, prior, failure, _, _, remaining| {
                planner_calls += 1;
                assert!(matches!(
                    prior.observations().last(),
                    Some(WorkspaceObservation::ProcessFinished { result }) if result == failure
                ));
                correction_plan(remaining, FILTER)
            },
            &mut decisions,
        )
        .expect("record failed correction");

        let correction = result.correction_result().expect("one correction ran");
        assert_eq!(planner_calls, 1, "a second correction cycle is forbidden");
        assert_eq!(correction.stop_reason(), GoalTurnStopReason::ActionFailed);
        assert_eq!(
            result.test_verification(),
            ProcessTestVerificationStatus::Failed
        );
        assert_ne!(
            result.final_verification().status,
            CompletionVerificationStatus::Passed
        );
        assert_eq!(
            session.get_task(task_id).expect("task").state(),
            TaskState::Failed
        );
        assert_eq!(
            session.offline_cargo_filters_for_test(task_id),
            [Some(FILTER.to_owned()), Some(FILTER.to_owned())]
        );
    }
}

#[test]
fn a_workspace_edit_after_the_rerun_invalidates_test_verification() {
    let fixture = TempWorkspace::new();
    let first_failure = process_result(
        ProcessOutcome::Exited(101),
        "running 1 test\n",
        "test focused_test ... FAILED\n",
        Some(FILTER),
        true,
        Some(1),
    );
    let later_pass = process_result(
        ProcessOutcome::Exited(0),
        "running 1 test\ntest focused_test ... ok\n",
        "",
        Some(FILTER),
        true,
        Some(1),
    );
    let (mut session, task_id, turn_id) =
        running_session(&fixture.workspace, [first_failure, later_pass]);
    let mut decisions = ScriptedDecisions(VecDeque::from([
        focused_test_action(),
        WorkspaceAction::Complete {
            result: "must not claim the test covers a later edit".to_owned(),
        },
    ]));

    let result = run_goal_turn_with_process_failure_correction(
        &mut session,
        task_id,
        turn_id,
        GOAL,
        5,
        &[required_check()],
        |_, turn_result| evidence_for_correction_file(&fixture.workspace, turn_result),
        |_, _, _, _, _, _, remaining| {
            WorkspacePlan::try_from_actions(
                vec![
                    WorkspaceAction::CreateFile {
                        path: PathBuf::from("correction.txt"),
                        contents: "first correction".to_owned(),
                    },
                    focused_test_action(),
                    WorkspaceAction::CreateFile {
                        path: PathBuf::from("changed_after_test.txt"),
                        contents: "not covered by the passing test".to_owned(),
                    },
                ],
                remaining,
            )
        },
        &mut decisions,
    )
    .expect("record post-test workspace edit");

    assert_eq!(
        result.test_verification(),
        ProcessTestVerificationStatus::Failed
    );
    assert_eq!(
        session.get_task(task_id).expect("task").state(),
        TaskState::Failed
    );
}

#[test]
fn insufficient_action_budget_does_not_request_a_correction_or_pass() {
    let fixture = TempWorkspace::new();
    let first_failure = process_result(
        ProcessOutcome::Exited(101),
        "running 1 test\n",
        "test focused_test ... FAILED\n",
        Some(FILTER),
        true,
        Some(1),
    );
    let (mut session, task_id, turn_id) = running_session(&fixture.workspace, [first_failure]);
    let mut decisions = ScriptedDecisions(VecDeque::from([focused_test_action()]));
    let mut planner_calls = 0;

    let result = run_goal_turn_with_process_failure_correction(
        &mut session,
        task_id,
        turn_id,
        GOAL,
        4,
        &[required_check()],
        |_, turn_result| evidence_for_correction_file(&fixture.workspace, turn_result),
        |_, _, _, _, _, _, _| {
            planner_calls += 1;
            Err(WorkspacePlanError::InvalidResponse)
        },
        &mut decisions,
    )
    .expect("stop after the first failed result when budget is insufficient");

    assert_eq!(planner_calls, 0);
    assert!(result.correction_result().is_none());
    assert_eq!(
        result.test_verification(),
        ProcessTestVerificationStatus::Failed
    );
    assert_eq!(
        result.initial_result().stop_reason(),
        GoalTurnStopReason::ActionFailed
    );
    assert_eq!(
        session.get_task(task_id).expect("task").state(),
        TaskState::Failed
    );
    assert_eq!(session.offline_cargo_filters_for_test(task_id).len(), 1);
}

#[test]
fn terminal_non_test_process_outcome_stops_without_correction_or_success() {
    for (outcome, truncated, cleanup_confirmed) in [
        (ProcessOutcome::Denied, false, true),
        (ProcessOutcome::InvalidTestFilter, false, true),
        (ProcessOutcome::SandboxUnavailable, false, true),
        (ProcessOutcome::SandboxSetupFailed, false, true),
        (ProcessOutcome::SpawnFailed, false, true),
        (ProcessOutcome::Signaled(9), false, true),
        (ProcessOutcome::TimedOut, false, true),
        (ProcessOutcome::Cancelled, false, true),
        (
            ProcessOutcome::ResourceLimitExceeded {
                resource: ProcessResource::Cpu,
            },
            false,
            true,
        ),
        (ProcessOutcome::OutcomeUnknown, false, true),
        (ProcessOutcome::OutputLimitExceeded, true, true),
        (ProcessOutcome::Exited(101), false, false),
    ] {
        let fixture = TempWorkspace::new();
        let terminal = ProcessResult {
            truncated,
            cleanup_confirmed,
            ..process_result(outcome, "bounded output", "", Some(FILTER), false, None)
        };
        let (mut session, task_id, turn_id) = running_session(&fixture.workspace, [terminal]);
        let mut decisions = ScriptedDecisions(VecDeque::from([focused_test_action()]));
        let mut planner_calls = 0;

        let result = run_goal_turn_with_process_failure_correction(
            &mut session,
            task_id,
            turn_id,
            GOAL,
            5,
            &[required_check()],
            |_, turn_result| evidence_for_correction_file(&fixture.workspace, turn_result),
            |_, _, _, _, _, _, _| {
                planner_calls += 1;
                Err(WorkspacePlanError::InvalidResponse)
            },
            &mut decisions,
        )
        .expect("preserve terminal process result");

        assert_eq!(planner_calls, 0, "terminal outcome must not be retried");
        assert!(result.correction_result().is_none());
        assert_eq!(
            result.test_verification(),
            ProcessTestVerificationStatus::Failed
        );
        assert_ne!(
            result.final_verification().status,
            CompletionVerificationStatus::Passed
        );
        assert_eq!(
            session.get_task(task_id).expect("task").state(),
            TaskState::Failed
        );
    }
}

#[test]
fn initial_complete_test_pass_keeps_the_no_failure_path() {
    let fixture = TempWorkspace::new();
    let success = process_result(
        ProcessOutcome::Exited(0),
        "running 1 test\ntest focused_test ... ok\n",
        "",
        Some(FILTER),
        true,
        Some(1),
    );
    let (mut session, task_id, turn_id) = running_session(&fixture.workspace, [success]);
    let mut decisions = ScriptedDecisions(VecDeque::from([
        focused_test_action(),
        WorkspaceAction::Complete {
            result: "test passed".to_owned(),
        },
    ]));
    let mut planner_calls = 0;

    let result = run_goal_turn_with_process_failure_correction(
        &mut session,
        task_id,
        turn_id,
        GOAL,
        5,
        &[required_check()],
        |_, _| {
            vec![CompletionCheckEvidence {
                check_id: "correction_file_exists".to_owned(),
                status: CompletionCheckEvidenceStatus::Passed,
                source: CompletionEvidenceSource::DeterministicLocalCheck,
                summary: "the independent fixture check passed".to_owned(),
            }]
        },
        |_, _, _, _, _, _, _| {
            planner_calls += 1;
            Err(WorkspacePlanError::InvalidResponse)
        },
        &mut decisions,
    )
    .expect("keep existing no-failure behavior");

    assert_eq!(planner_calls, 0);
    assert!(result.correction_result().is_none());
    assert_eq!(
        result.test_verification(),
        ProcessTestVerificationStatus::Passed
    );
    assert_eq!(
        result.final_verification().status,
        CompletionVerificationStatus::Passed
    );
    assert_eq!(
        session.get_task(task_id).expect("task").state(),
        TaskState::Succeeded
    );
}
