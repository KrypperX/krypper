use super::super::turn::ActionPermissionGate;
use super::super::{BoundedDecisionSource, GoalTurnError, GoalTurnResult, GoalTurnStopReason};
use super::{
    create_follow_up_turn, fail_correction_task, last_correctable_process_failure,
    run_goal_turn_with_impact_checked_plan_and_gate, run_goal_turn_with_plan_result,
    stop_reason_after_test_verification, task_test_verification, MIN_PROCESS_CORRECTION_ACTIONS,
};
use super::{process_test_verification, ProcessTestVerificationStatus, WorkspaceObservation};
use crate::brain::{WorkspacePlan, WorkspacePlanError};
use crate::harness::impact::ImpactCheckedPlan;
use crate::harness::verification::{
    reconcile_task_state_with_checks, verify_completion_checks, CompletionCheckEvidence,
    CompletionVerification, CompletionVerificationStatus, RequiredCompletionCheck,
};
use crate::task_lifecycle::TaskSession;
use crate::{ProcessExecutionProfile, ProcessResult};
use std::fmt;
use std::io;
use uuid::Uuid;

// The correction needs a plan decision, a workspace operation, and task control.
const MIN_COMPLETION_CORRECTION_ACTIONS: usize = 3;
/// Runs the opt-in independent-check flow and permits at most one bounded correction.
///
/// The initial turn and optional initial plan use the existing Harness path. `check_evidence`
/// must use TaskSession observations or deterministic local checks outside Brain. The same
/// decision source is passed to the correction planner and both Harness turns so its decision
/// budget is shared. The caller must pass the original total action budget; correction receives
/// only the slots left after the initial turn. A correction is considered only after a completed
/// initial turn whose checks are failed or unknown. TaskSession is transitioned to success only
/// after the final independent checks pass on a completed turn. A correction-phase
/// error fails the running task after closing any still-running correction turn.
#[allow(clippy::too_many_arguments)] // Session, IDs, goal, budget, plan, checks, and correction hooks are distinct inputs.
pub fn run_goal_turn_with_completion_correction<D, E, P, PE>(
    session: &mut TaskSession,
    task_id: Uuid,
    turn_id: Uuid,
    goal: &str,
    max_actions: usize,
    initial_plan: Option<Result<WorkspacePlan, WorkspacePlanError>>,
    required_checks: &[RequiredCompletionCheck],
    check_evidence: E,
    correction_plan: P,
    decision_source: &mut D,
) -> Result<CompletionCorrectionResult, CompletionCorrectionError>
where
    D: BoundedDecisionSource + ?Sized,
    E: FnMut(&TaskSession, &GoalTurnResult) -> Vec<CompletionCheckEvidence>,
    P: FnMut(
        &mut D,
        &TaskSession,
        &GoalTurnResult,
        &CompletionVerification,
        &str,
        usize,
    ) -> Result<WorkspacePlan, PE>,
    PE: fmt::Display,
{
    run_goal_turn_with_completion_correction_inner(
        session,
        task_id,
        turn_id,
        goal,
        max_actions,
        initial_plan.map(InitialPlan::Workspace),
        required_checks,
        check_evidence,
        correction_plan,
        decision_source,
    )
}

/// Runs the independent-check flow using an impact-reviewed initial plan and at most one
/// bounded correction.
#[allow(clippy::too_many_arguments)] // Inputs mirror the existing completion-correction API.
pub fn run_goal_turn_with_impact_checked_completion_correction<D, E, P, PE>(
    session: &mut TaskSession,
    task_id: Uuid,
    turn_id: Uuid,
    goal: &str,
    max_actions: usize,
    initial_plan: Option<Result<ImpactCheckedPlan, WorkspacePlanError>>,
    required_checks: &[RequiredCompletionCheck],
    check_evidence: E,
    correction_plan: P,
    decision_source: &mut D,
) -> Result<CompletionCorrectionResult, CompletionCorrectionError>
where
    D: BoundedDecisionSource + ?Sized,
    E: FnMut(&TaskSession, &GoalTurnResult) -> Vec<CompletionCheckEvidence>,
    P: FnMut(
        &mut D,
        &TaskSession,
        Uuid,
        Uuid,
        Option<&ProcessResult>,
        &GoalTurnResult,
        &CompletionVerification,
        &str,
        usize,
    ) -> Result<ImpactCheckedPlan, PE>,
    PE: fmt::Display,
{
    run_goal_turn_with_impact_checked_completion_correction_and_gate(
        session,
        task_id,
        turn_id,
        goal,
        max_actions,
        initial_plan,
        required_checks,
        check_evidence,
        correction_plan,
        decision_source,
        None,
    )
}

/// Runs impact-checked completion correction through the host action permission gate.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_goal_turn_with_impact_checked_completion_correction_and_permission_gate<
    D,
    E,
    P,
    PE,
>(
    session: &mut TaskSession,
    task_id: Uuid,
    turn_id: Uuid,
    goal: &str,
    max_actions: usize,
    initial_plan: Option<Result<ImpactCheckedPlan, WorkspacePlanError>>,
    required_checks: &[RequiredCompletionCheck],
    check_evidence: E,
    correction_plan: P,
    decision_source: &mut D,
    permission_gate: &mut ActionPermissionGate<'_>,
) -> Result<CompletionCorrectionResult, CompletionCorrectionError>
where
    D: BoundedDecisionSource + ?Sized,
    E: FnMut(&TaskSession, &GoalTurnResult) -> Vec<CompletionCheckEvidence>,
    P: FnMut(
        &mut D,
        &TaskSession,
        Uuid,
        Uuid,
        Option<&ProcessResult>,
        &GoalTurnResult,
        &CompletionVerification,
        &str,
        usize,
    ) -> Result<ImpactCheckedPlan, PE>,
    PE: fmt::Display,
{
    run_goal_turn_with_impact_checked_completion_correction_and_gate(
        session,
        task_id,
        turn_id,
        goal,
        max_actions,
        initial_plan,
        required_checks,
        check_evidence,
        correction_plan,
        decision_source,
        Some(permission_gate),
    )
}

#[allow(clippy::too_many_arguments)]
fn run_goal_turn_with_impact_checked_completion_correction_and_gate<D, E, P, PE>(
    session: &mut TaskSession,
    task_id: Uuid,
    turn_id: Uuid,
    goal: &str,
    max_actions: usize,
    initial_plan: Option<Result<ImpactCheckedPlan, WorkspacePlanError>>,
    required_checks: &[RequiredCompletionCheck],
    mut check_evidence: E,
    mut correction_plan: P,
    decision_source: &mut D,
    mut permission_gate: Option<&mut ActionPermissionGate<'_>>,
) -> Result<CompletionCorrectionResult, CompletionCorrectionError>
where
    D: BoundedDecisionSource + ?Sized,
    E: FnMut(&TaskSession, &GoalTurnResult) -> Vec<CompletionCheckEvidence>,
    P: FnMut(
        &mut D,
        &TaskSession,
        Uuid,
        Uuid,
        Option<&ProcessResult>,
        &GoalTurnResult,
        &CompletionVerification,
        &str,
        usize,
    ) -> Result<ImpactCheckedPlan, PE>,
    PE: fmt::Display,
{
    let initial_result = run_goal_turn_with_impact_checked_plan_and_gate(
        session,
        task_id,
        turn_id,
        goal,
        max_actions,
        initial_plan.unwrap_or(Err(WorkspacePlanError::InvalidResponse)),
        decision_source,
        permission_gate.as_deref_mut(),
    )
    .map_err(CompletionCorrectionError::Execution)?;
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
    let process_failure = last_correctable_process_failure(&initial_result);
    if (!initial_is_complete && process_failure.is_none())
        || (process_failure.is_none()
            && initial_verification.status == CompletionVerificationStatus::Passed)
    {
        return finish_completion_without_correction(
            session,
            task_id,
            initial_result,
            initial_verification,
            required_checks,
            &initial_evidence,
        );
    }

    let remaining_actions = max_actions.saturating_sub(initial_result.actions_taken());
    let minimum_correction_actions = if process_failure.is_some() {
        MIN_PROCESS_CORRECTION_ACTIONS + 2
    } else {
        MIN_COMPLETION_CORRECTION_ACTIONS + 2
    };
    if remaining_actions < minimum_correction_actions {
        return finish_completion_without_correction(
            session,
            task_id,
            initial_result,
            initial_verification,
            required_checks,
            &initial_evidence,
        );
    }

    let correction_turn_id = match create_follow_up_turn(session, task_id) {
        Ok(id) => id,
        Err(error) => {
            fail_correction_task(session, task_id, None)
                .map_err(CompletionCorrectionError::Session)?;
            return Err(CompletionCorrectionError::Session(error));
        }
    };
    let plan = correction_plan(
        decision_source,
        session,
        task_id,
        correction_turn_id,
        process_failure,
        &initial_result,
        &initial_verification,
        goal,
        remaining_actions,
    )
    .map_err(|_| WorkspacePlanError::InvalidResponse);
    let correction_result = match run_goal_turn_with_impact_checked_plan_and_gate(
        session,
        task_id,
        correction_turn_id,
        goal,
        remaining_actions,
        plan,
        decision_source,
        permission_gate,
    ) {
        Ok(result) => result,
        Err(error) => {
            fail_correction_task(session, task_id, Some(correction_turn_id))
                .map_err(CompletionCorrectionError::Session)?;
            return Err(CompletionCorrectionError::Execution(error));
        }
    };
    let test_was_requested = initial_result
        .observations()
        .iter()
        .chain(correction_result.observations())
        .any(|observation| {
            matches!(
                observation,
                WorkspaceObservation::ProcessFinished { result }
                    if result.profile == ProcessExecutionProfile::OfflineCargoTest
            )
        });
    let current_test_verification = if test_was_requested {
        Some(process_test_verification(
            &correction_result,
            true,
            process_failure,
        ))
    } else {
        None
    };
    let test_verification = task_test_verification(session, task_id, current_test_verification);
    let final_evidence = check_evidence(session, &correction_result);
    let final_stop_reason =
        stop_reason_after_test_verification(correction_result.stop_reason(), test_verification);
    let final_verification = reconcile_task_state_with_checks(
        session,
        task_id,
        final_stop_reason,
        required_checks,
        &final_evidence,
    )
    .map_err(CompletionCorrectionError::Session)?;
    Ok(CompletionCorrectionResult {
        initial_result,
        initial_verification,
        correction_result: Some(correction_result),
        final_verification,
        test_verification,
        final_stop_reason,
    })
}

enum InitialPlan {
    Workspace(Result<WorkspacePlan, WorkspacePlanError>),
}

#[allow(clippy::too_many_arguments)] // Mirrors the public correction inputs while sharing lifecycle logic.
fn run_goal_turn_with_completion_correction_inner<D, E, P, PE>(
    session: &mut TaskSession,
    task_id: Uuid,
    turn_id: Uuid,
    goal: &str,
    max_actions: usize,
    initial_plan: Option<InitialPlan>,
    required_checks: &[RequiredCompletionCheck],
    mut check_evidence: E,
    mut correction_plan: P,
    decision_source: &mut D,
) -> Result<CompletionCorrectionResult, CompletionCorrectionError>
where
    D: BoundedDecisionSource + ?Sized,
    E: FnMut(&TaskSession, &GoalTurnResult) -> Vec<CompletionCheckEvidence>,
    P: FnMut(
        &mut D,
        &TaskSession,
        &GoalTurnResult,
        &CompletionVerification,
        &str,
        usize,
    ) -> Result<WorkspacePlan, PE>,
    PE: fmt::Display,
{
    let initial_result = match initial_plan {
        Some(InitialPlan::Workspace(plan)) => run_goal_turn_with_plan_result(
            session,
            task_id,
            turn_id,
            goal,
            max_actions,
            plan,
            decision_source,
            None,
        ),
        None => super::super::turn::run_goal_turn_with_budget_and_extensions(
            session,
            task_id,
            turn_id,
            goal,
            max_actions,
            decision_source,
            None,
        ),
    }
    .map_err(CompletionCorrectionError::Execution)?;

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
    if !initial_is_complete || initial_verification.status == CompletionVerificationStatus::Passed {
        return finish_completion_without_correction(
            session,
            task_id,
            initial_result,
            initial_verification,
            required_checks,
            &initial_evidence,
        );
    }

    let remaining_actions = max_actions.saturating_sub(initial_result.actions_taken());
    if remaining_actions < MIN_COMPLETION_CORRECTION_ACTIONS {
        return finish_completion_without_correction(
            session,
            task_id,
            initial_result,
            initial_verification,
            required_checks,
            &initial_evidence,
        );
    }

    let plan = correction_plan(
        decision_source,
        session,
        &initial_result,
        &initial_verification,
        goal,
        remaining_actions,
    );
    let correction_turn_id = match create_follow_up_turn(session, task_id) {
        Ok(id) => id,
        Err(error) => {
            fail_correction_task(session, task_id, None)
                .map_err(CompletionCorrectionError::Session)?;
            return Err(CompletionCorrectionError::Session(error));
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
                .map_err(CompletionCorrectionError::Session)?;
            return Err(CompletionCorrectionError::Execution(error));
        }
    };
    let final_evidence = check_evidence(session, &correction_result);
    let test_verification = task_test_verification(session, task_id, None);
    let final_stop_reason =
        stop_reason_after_test_verification(correction_result.stop_reason(), test_verification);
    let final_verification = reconcile_task_state_with_checks(
        session,
        task_id,
        final_stop_reason,
        required_checks,
        &final_evidence,
    )
    .map_err(CompletionCorrectionError::Session)?;

    Ok(CompletionCorrectionResult {
        initial_result,
        initial_verification,
        correction_result: Some(correction_result),
        final_verification,
        test_verification,
        final_stop_reason,
    })
}

/// Results and independent evidence from the initial turn and optional correction turn.
#[derive(Debug)]
pub struct CompletionCorrectionResult {
    initial_result: GoalTurnResult,
    initial_verification: CompletionVerification,
    correction_result: Option<GoalTurnResult>,
    final_verification: CompletionVerification,
    test_verification: Option<ProcessTestVerificationStatus>,
    final_stop_reason: GoalTurnStopReason,
}

impl CompletionCorrectionResult {
    /// Returns the result of the initial Harness turn.
    pub fn initial_result(&self) -> &GoalTurnResult {
        &self.initial_result
    }

    /// Returns the initial independent completion-check result.
    pub fn initial_verification(&self) -> &CompletionVerification {
        &self.initial_verification
    }

    /// Returns the single correction turn result, if a correction was attempted.
    pub fn correction_result(&self) -> Option<&GoalTurnResult> {
        self.correction_result.as_ref()
    }

    /// Returns the independent checks that determine the final task state.
    pub fn final_verification(&self) -> &CompletionVerification {
        &self.final_verification
    }

    /// Returns test evidence when either turn requested an offline Cargo test.
    pub fn test_verification(&self) -> Option<ProcessTestVerificationStatus> {
        self.test_verification
    }

    /// Returns the effective stop reason after test evidence has been applied.
    pub fn final_stop_reason(&self) -> GoalTurnStopReason {
        self.final_stop_reason
    }
}

/// An error while executing the opt-in completion-check and correction flow.
#[derive(Debug)]
pub enum CompletionCorrectionError {
    /// A Harness turn could not run or be recorded.
    Execution(GoalTurnError),
    /// A TaskSession lifecycle operation could not be completed.
    Session(io::Error),
}

impl fmt::Display for CompletionCorrectionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Execution(error) => error.fmt(formatter),
            Self::Session(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for CompletionCorrectionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Execution(error) => Some(error),
            Self::Session(error) => Some(error),
        }
    }
}

pub(super) fn finish_completion_without_correction(
    session: &mut TaskSession,
    task_id: Uuid,
    initial_result: GoalTurnResult,
    initial_verification: CompletionVerification,
    required_checks: &[RequiredCompletionCheck],
    initial_evidence: &[CompletionCheckEvidence],
) -> Result<CompletionCorrectionResult, CompletionCorrectionError> {
    let current_test_verification = initial_result
        .observations()
        .iter()
        .any(|observation| {
            matches!(
                observation,
                WorkspaceObservation::ProcessFinished { result }
                    if result.profile == ProcessExecutionProfile::OfflineCargoTest
            )
        })
        .then(|| process_test_verification(&initial_result, false, None));
    let test_verification = task_test_verification(session, task_id, current_test_verification);
    let final_stop_reason =
        stop_reason_after_test_verification(initial_result.stop_reason(), test_verification);
    let final_verification = reconcile_task_state_with_checks(
        session,
        task_id,
        final_stop_reason,
        required_checks,
        initial_evidence,
    )
    .map_err(CompletionCorrectionError::Session)?;

    Ok(CompletionCorrectionResult {
        initial_result,
        initial_verification,
        correction_result: None,
        final_verification,
        test_verification,
        final_stop_reason,
    })
}
