use super::super::turn::run_goal_turn_with_budget_and_extensions;
use super::super::{
    BoundedDecisionSource, GoalTurnError, GoalTurnResult, GoalTurnStopReason, WorkspaceObservation,
};
use super::{
    create_follow_up_turn, fail_correction_task, process_test_verification,
    run_goal_turn_with_plan_result, stop_reason_after_test_verification, task_test_verification,
    ProcessTestVerificationStatus,
};
use crate::brain::WorkspacePlan;
use crate::harness::verification::{
    reconcile_task_state_with_checks, verify_completion_checks, CompletionCheckEvidence,
    CompletionVerification, RequiredCompletionCheck,
};
use crate::task_lifecycle::TaskSession;
use crate::{ProcessExecutionProfile, ProcessOutcome, ProcessResult};
use std::fmt;
use std::io;
use uuid::Uuid;

// The correction needs a plan decision, a workspace operation, a focused test rerun, and task
// control to complete and verify the repair.
pub(super) const MIN_PROCESS_CORRECTION_ACTIONS: usize = 4;

/// Runs one task turn and permits a single correction for a complete offline Cargo failure.
///
/// A correction is eligible only when the last observation is a complete, cleanup-confirmed
/// Cargo nonzero exit or a typed zero-match result. It runs as a new turn in the same task and
/// receives only the original action-budget slots left after the first attempt. A later test
/// observation verifies tests only when it is complete, successful, ran at least one test, and
/// followed the last workspace mutation. Existing independent completion checks remain required
/// for task success. Correction-phase errors fail the running task after
/// closing any still-running correction turn.
#[allow(clippy::too_many_arguments)] // Session, IDs, goal, budget, checks, and correction hooks are distinct inputs.
pub fn run_goal_turn_with_process_failure_correction<D, E, P, PE>(
    session: &mut TaskSession,
    task_id: Uuid,
    turn_id: Uuid,
    goal: &str,
    max_actions: usize,
    required_checks: &[RequiredCompletionCheck],
    check_evidence: E,
    correction_plan: P,
    decision_source: &mut D,
) -> Result<ProcessFailureCorrectionResult, ProcessFailureCorrectionError>
where
    D: BoundedDecisionSource + ?Sized,
    E: FnMut(&TaskSession, &GoalTurnResult) -> Vec<CompletionCheckEvidence>,
    P: FnMut(
        &mut D,
        &TaskSession,
        &GoalTurnResult,
        &ProcessResult,
        &CompletionVerification,
        &str,
        usize,
    ) -> Result<WorkspacePlan, PE>,
    PE: fmt::Display,
{
    run_goal_turn_with_process_failure_correction_inner(
        session,
        task_id,
        turn_id,
        goal,
        max_actions,
        required_checks,
        check_evidence,
        correction_plan,
        decision_source,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_goal_turn_with_process_failure_correction_inner<D, E, P, PE>(
    session: &mut TaskSession,
    task_id: Uuid,
    turn_id: Uuid,
    goal: &str,
    max_actions: usize,
    required_checks: &[RequiredCompletionCheck],
    mut check_evidence: E,
    mut correction_plan: P,
    decision_source: &mut D,
) -> Result<ProcessFailureCorrectionResult, ProcessFailureCorrectionError>
where
    D: BoundedDecisionSource + ?Sized,
    E: FnMut(&TaskSession, &GoalTurnResult) -> Vec<CompletionCheckEvidence>,
    P: FnMut(
        &mut D,
        &TaskSession,
        &GoalTurnResult,
        &ProcessResult,
        &CompletionVerification,
        &str,
        usize,
    ) -> Result<WorkspacePlan, PE>,
    PE: fmt::Display,
{
    let initial_result = run_goal_turn_with_budget_and_extensions(
        session,
        task_id,
        turn_id,
        goal,
        max_actions,
        decision_source,
        None,
    )
    .map_err(ProcessFailureCorrectionError::Execution)?;

    let initial_is_complete = matches!(
        initial_result.stop_reason(),
        GoalTurnStopReason::Completed | GoalTurnStopReason::ActionCompleted
    );
    let initial_evidence = if initial_is_complete {
        check_evidence(session, &initial_result)
    } else {
        Vec::new()
    };
    let initial_verification = verify_completion_checks(required_checks, &initial_evidence);
    let Some(failure) = last_correctable_process_failure(&initial_result) else {
        let test_verification = process_test_verification(&initial_result, false, None);
        return finish_process_without_correction(
            session,
            task_id,
            initial_result,
            initial_verification,
            required_checks,
            &initial_evidence,
            test_verification,
        );
    };

    let remaining_actions = max_actions.saturating_sub(initial_result.actions_taken());
    if remaining_actions < MIN_PROCESS_CORRECTION_ACTIONS {
        return finish_process_without_correction(
            session,
            task_id,
            initial_result,
            initial_verification,
            required_checks,
            &initial_evidence,
            ProcessTestVerificationStatus::Failed,
        );
    }

    let plan = correction_plan(
        decision_source,
        session,
        &initial_result,
        failure,
        &initial_verification,
        goal,
        remaining_actions,
    );
    let correction_turn_id = match create_follow_up_turn(session, task_id) {
        Ok(id) => id,
        Err(error) => {
            fail_correction_task(session, task_id, None)
                .map_err(ProcessFailureCorrectionError::Session)?;
            return Err(ProcessFailureCorrectionError::Session(error));
        }
    };
    let correction_result = match run_goal_turn_with_plan_result(
        session,
        task_id,
        correction_turn_id,
        goal,
        remaining_actions,
        plan,
        decision_source,
        None,
    ) {
        Ok(result) => result,
        Err(error) => {
            fail_correction_task(session, task_id, Some(correction_turn_id))
                .map_err(ProcessFailureCorrectionError::Session)?;
            return Err(ProcessFailureCorrectionError::Execution(error));
        }
    };
    let test_verification = task_test_verification(
        session,
        task_id,
        Some(process_test_verification(
            &correction_result,
            true,
            Some(failure),
        )),
    )
    .unwrap_or(ProcessTestVerificationStatus::Failed);
    let final_evidence = check_evidence(session, &correction_result);
    let final_stop_reason = stop_reason_after_test_verification(
        correction_result.stop_reason(),
        Some(test_verification),
    );
    let final_verification = reconcile_task_state_with_checks(
        session,
        task_id,
        final_stop_reason,
        required_checks,
        &final_evidence,
    )
    .map_err(ProcessFailureCorrectionError::Session)?;

    Ok(ProcessFailureCorrectionResult {
        initial_result,
        initial_verification,
        correction_result: Some(correction_result),
        final_verification,
        test_verification,
        final_stop_reason,
    })
}

pub(super) fn last_correctable_process_failure(result: &GoalTurnResult) -> Option<&ProcessResult> {
    if result.stop_reason() != GoalTurnStopReason::ActionFailed {
        return None;
    }
    let Some(WorkspaceObservation::ProcessFinished { result }) = result.observations().last()
    else {
        return None;
    };
    if result.profile != ProcessExecutionProfile::OfflineCargoTest {
        return None;
    }
    let complete = !result.truncated && result.cleanup_confirmed;
    let determinate_failure = match result.outcome {
        ProcessOutcome::Exited(code) => code != 0,
        ProcessOutcome::NoTestsMatched => {
            result.test_filter.is_some() && !result.tests_ran && result.executed_tests == Some(0)
        }
        _ => false,
    };
    (complete && determinate_failure).then_some(result)
}

/// Results and separate completion-check and test evidence for one process correction flow.
#[derive(Debug)]
pub struct ProcessFailureCorrectionResult {
    initial_result: GoalTurnResult,
    initial_verification: CompletionVerification,
    correction_result: Option<GoalTurnResult>,
    final_verification: CompletionVerification,
    test_verification: ProcessTestVerificationStatus,
    final_stop_reason: GoalTurnStopReason,
}

impl ProcessFailureCorrectionResult {
    /// Returns the first Harness turn, including any original typed process failure evidence.
    pub fn initial_result(&self) -> &GoalTurnResult {
        &self.initial_result
    }

    /// Returns the initial independent completion-check result.
    pub fn initial_verification(&self) -> &CompletionVerification {
        &self.initial_verification
    }

    /// Returns the one correction turn, if an eligible process failure received enough budget.
    pub fn correction_result(&self) -> Option<&GoalTurnResult> {
        self.correction_result.as_ref()
    }

    /// Returns the independent completion checks after the final turn.
    pub fn final_verification(&self) -> &CompletionVerification {
        &self.final_verification
    }

    /// Returns whether complete test evidence passed after any correction.
    pub fn test_verification(&self) -> ProcessTestVerificationStatus {
        self.test_verification
    }

    /// Returns the effective stop reason after test evidence has been applied.
    pub fn final_stop_reason(&self) -> GoalTurnStopReason {
        self.final_stop_reason
    }
}

/// An error while executing the opt-in process-failure correction flow.
#[derive(Debug)]
pub enum ProcessFailureCorrectionError {
    /// A Harness turn could not run or be recorded.
    Execution(GoalTurnError),
    /// A TaskSession lifecycle operation could not be completed.
    Session(io::Error),
}

impl fmt::Display for ProcessFailureCorrectionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Execution(error) => error.fmt(formatter),
            Self::Session(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for ProcessFailureCorrectionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Execution(error) => Some(error),
            Self::Session(error) => Some(error),
        }
    }
}

/// Fail a correction task only after closing an active follow-up turn. The original
/// execution error remains the caller-visible error when cleanup succeeds.
fn finish_process_without_correction(
    session: &mut TaskSession,
    task_id: Uuid,
    initial_result: GoalTurnResult,
    initial_verification: CompletionVerification,
    required_checks: &[RequiredCompletionCheck],
    initial_evidence: &[CompletionCheckEvidence],
    test_verification: ProcessTestVerificationStatus,
) -> Result<ProcessFailureCorrectionResult, ProcessFailureCorrectionError> {
    let test_verification = task_test_verification(session, task_id, Some(test_verification))
        .unwrap_or(ProcessTestVerificationStatus::Failed);
    let final_stop_reason =
        stop_reason_after_test_verification(initial_result.stop_reason(), Some(test_verification));
    let final_verification = reconcile_task_state_with_checks(
        session,
        task_id,
        final_stop_reason,
        required_checks,
        initial_evidence,
    )
    .map_err(ProcessFailureCorrectionError::Session)?;

    Ok(ProcessFailureCorrectionResult {
        initial_result,
        initial_verification,
        correction_result: None,
        final_verification,
        test_verification,
        final_stop_reason,
    })
}
