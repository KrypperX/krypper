use super::turn::ActionPermissionGate;
use super::{
    workspace_action_name, workspace_mutation_target, BoundedDecisionSource, GoalTurnError,
    GoalTurnResult, GoalTurnStopReason, WorkspaceAction, WorkspaceObservation,
};
use crate::brain::{OllamaDecisionSource, WorkspacePlan, WorkspacePlanError};
use crate::harness::context::collect_repository_context;
use crate::harness::impact::{
    analyze_plan, ImpactAnalysisError, ImpactCheckedPlan, ImpactCoverage, ImpactReport,
    PublicApiStatus,
};
use crate::harness::verification::{
    reconcile_task_state_with_checks, verify_completion_checks, CompletionCheckEvidence,
    CompletionVerification, CompletionVerificationStatus, RequiredCompletionCheck,
};
use crate::task_lifecycle::{
    TaskSession, TaskState, TurnActivityAction, TurnActivitySummary, TurnOutcome, TurnState,
};
use crate::tools::registry::workspace_operations;
use crate::{ProcessExecutionProfile, ProcessOutcome, ProcessResult};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use uuid::Uuid;

/// Reads root guidance before proposing targets, then supplies applicable nested guidance before
/// requesting the plan that Harness may execute.
///
/// Every guidance read uses the captured workspace root, no-follow descriptor checks, and the
/// existing 16 KiB UTF-8/context boundary. Missing guidance leaves the planner prompt unchanged.
/// Unsafe guidance and target paths fail before a plan can reach the executor. Guidance remains
/// untrusted prompt context; the resulting plan is validated and executed through the existing
/// Harness path.
pub fn create_plan_with_workspace_context(
    session: &TaskSession,
    task_id: Uuid,
    decision_source: &mut OllamaDecisionSource,
    goal: &str,
    observations: &[WorkspaceObservation],
    action_budget: usize,
) -> Result<WorkspacePlan, WorkspacePlanError> {
    let plan = propose_plan_with_workspace_context(
        session,
        task_id,
        decision_source,
        goal,
        observations,
        action_budget,
    )?;
    let guidance = plan.project_guidance_context().map(str::to_owned);
    decision_source.accept_plan_with_project_guidance(plan, action_budget, guidance)
}

fn propose_plan_with_workspace_context(
    session: &TaskSession,
    task_id: Uuid,
    decision_source: &mut OllamaDecisionSource,
    goal: &str,
    observations: &[WorkspaceObservation],
    action_budget: usize,
) -> Result<WorkspacePlan, WorkspacePlanError> {
    let root_guidance = session
        .read_root_project_guidance(task_id)
        .map_err(WorkspacePlanError::RootGuidanceRead)?;
    let proposal = decision_source.propose_plan_with_project_guidance(
        goal,
        observations,
        action_budget,
        root_guidance.as_deref(),
        None,
    )?;
    let proposal_targets = plan_mutation_targets(&proposal);
    if proposal_targets.is_empty() {
        return Ok(proposal.with_project_guidance_context(root_guidance));
    }

    let proposed_guidance = session
        .read_project_guidance_for_targets(task_id, &proposal_targets)
        .map_err(WorkspacePlanError::RootGuidanceRead)?;
    if proposed_guidance == root_guidance {
        return Ok(proposal.with_project_guidance_context(proposed_guidance));
    }

    let final_plan = decision_source.propose_plan_with_project_guidance(
        goal,
        observations,
        action_budget,
        proposed_guidance.as_deref(),
        Some(&proposal_targets),
    )?;
    let final_targets = plan_mutation_targets(&final_plan);
    let final_guidance = session
        .read_project_guidance_for_targets(task_id, &final_targets)
        .map_err(WorkspacePlanError::RootGuidanceRead)?;
    if final_guidance != proposed_guidance {
        return Err(WorkspacePlanError::GuidanceTargetsChanged);
    }

    Ok(final_plan.with_project_guidance_context(final_guidance))
}

/// Proposes, analyzes, model-reviews, then re-analyzes a bounded workspace plan before execution.
/// A material change in the reviewed report receives one bounded confirmation review. Each
/// existing file may be mutated once in the plan so its full SHA-256 precondition remains
/// unambiguous at the atomic write boundary.
pub fn create_impact_checked_plan(
    session: &TaskSession,
    task_id: Uuid,
    turn_id: Uuid,
    decision_source: &mut OllamaDecisionSource,
    goal: &str,
    observations: &[WorkspaceObservation],
    action_budget: usize,
) -> Result<ImpactCheckedPlan, WorkspacePlanError> {
    let proposal = propose_plan_with_workspace_context(
        session,
        task_id,
        decision_source,
        goal,
        observations,
        action_budget,
    )?;
    check_and_review_impact_plan(
        session,
        task_id,
        turn_id,
        decision_source,
        goal,
        observations,
        action_budget,
        proposal,
        false,
    )
}

/// Analyzes and, when the report requires it, sends a prebuilt correction plan and its impact
/// report through the same model review before returning a guarded plan.
#[allow(clippy::too_many_arguments)]
pub(crate) fn review_existing_impact_plan(
    session: &TaskSession,
    task_id: Uuid,
    turn_id: Uuid,
    decision_source: &mut OllamaDecisionSource,
    goal: &str,
    observations: &[WorkspaceObservation],
    action_budget: usize,
    proposed_plan: WorkspacePlan,
) -> Result<ImpactCheckedPlan, WorkspacePlanError> {
    check_and_review_impact_plan(
        session,
        task_id,
        turn_id,
        decision_source,
        goal,
        observations,
        action_budget,
        proposed_plan,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn check_and_review_impact_plan(
    session: &TaskSession,
    task_id: Uuid,
    turn_id: Uuid,
    decision_source: &mut OllamaDecisionSource,
    goal: &str,
    observations: &[WorkspaceObservation],
    action_budget: usize,
    proposal: WorkspacePlan,
    correction_operations_already_charged: bool,
) -> Result<ImpactCheckedPlan, WorkspacePlanError> {
    let guidance = proposal.project_guidance_context().map(str::to_owned);
    let proposal_targets = plan_mutation_targets(&proposal);
    let current_guidance = if proposal_targets.is_empty() {
        session.read_root_project_guidance(task_id)
    } else {
        session.read_project_guidance_for_targets(task_id, &proposal_targets)
    }
    .map_err(WorkspacePlanError::RootGuidanceRead)?;
    if current_guidance != guidance {
        return Err(WorkspacePlanError::GuidanceTargetsChanged);
    }
    let proposal = proposal.with_project_guidance_context(current_guidance);
    let (initial_report, _) =
        analyze_plan(session, task_id, turn_id, &proposal).map_err(map_impact_error)?;
    let guidance = proposal.project_guidance_context().map(str::to_owned);
    if initial_report.files.is_empty() {
        let plan = if correction_operations_already_charged {
            proposal
        } else {
            decision_source.accept_plan_with_project_guidance(
                proposal,
                action_budget,
                guidance.clone(),
            )?
        };
        return Ok(ImpactCheckedPlan {
            plan,
            report: initial_report,
            expected_revisions: Default::default(),
        });
    }

    let mut review_slots_used = 0;
    let mut report_sent = None;
    let mut reviewed = proposal.clone();
    if impact_needs_model_review(&initial_report) {
        reviewed = request_impact_review(
            decision_source,
            goal,
            observations,
            action_budget,
            &reviewed,
            &initial_report,
            guidance.as_deref(),
            correction_operations_already_charged,
            review_slots_used,
        )?;
        review_slots_used = 1;
        report_sent = Some(initial_report.clone());
        reviewed = reviewed.with_project_guidance_context(guidance.clone());
    }

    let (mut report, mut expected_revisions) =
        analyze_reviewed_plan(session, task_id, turn_id, &reviewed, &guidance)?;
    if report_sent.is_none() && impact_needs_model_review(&report) {
        reviewed = request_impact_review(
            decision_source,
            goal,
            observations,
            action_budget,
            &reviewed,
            &report,
            guidance.as_deref(),
            correction_operations_already_charged,
            review_slots_used,
        )?;
        review_slots_used = 1;
        report_sent = Some(report.clone());
        reviewed = reviewed.with_project_guidance_context(guidance.clone());
        (report, expected_revisions) =
            analyze_reviewed_plan(session, task_id, turn_id, &reviewed, &guidance)?;
    }
    if report_sent.as_ref().is_some_and(|sent| sent != &report) {
        if review_slots_used >= 2 {
            return Err(WorkspacePlanError::InvalidOperation);
        }
        let confirmation = request_impact_review(
            decision_source,
            goal,
            observations,
            action_budget,
            &reviewed,
            &report,
            guidance.as_deref(),
            correction_operations_already_charged,
            review_slots_used,
        )?;
        if confirmation.operations() != reviewed.operations() {
            return Err(WorkspacePlanError::InvalidOperation);
        }
        let confirmation = confirmation.with_project_guidance_context(guidance.clone());
        review_slots_used += 1;
        let (confirmed_report, confirmed_revisions) =
            analyze_reviewed_plan(session, task_id, turn_id, &confirmation, &guidance)?;
        if confirmed_report != report || confirmed_revisions != expected_revisions {
            return Err(WorkspacePlanError::InvalidOperation);
        }
        reviewed = confirmation;
        report = confirmed_report;
        expected_revisions = confirmed_revisions;
    }

    let plan = if correction_operations_already_charged {
        decision_source.accept_impact_reviewed_correction_plan(
            reviewed,
            proposal.operations().len(),
            review_slots_used,
        )?
    } else if review_slots_used > 0 {
        decision_source.accept_impact_reviewed_plan(
            reviewed,
            action_budget,
            guidance,
            review_slots_used,
        )?
    } else {
        decision_source.accept_plan_with_project_guidance(reviewed, action_budget, guidance)?
    };
    Ok(ImpactCheckedPlan {
        plan,
        report,
        expected_revisions,
    })
}

fn impact_needs_model_review(report: &ImpactReport) -> bool {
    report.mutation_targets.len() > 1
        || report.truncated
        || !report.unknowns.is_empty()
        || report.coverage != Some(ImpactCoverage::Complete)
        || report
            .references
            .iter()
            .any(|reference| reference.may_remain_after_plan)
        || report.files.iter().any(|file| {
            matches!(
                file.public_api_status,
                PublicApiStatus::Changed | PublicApiStatus::Unknown
            )
        })
}

#[allow(clippy::too_many_arguments)]
fn request_impact_review(
    decision_source: &mut OllamaDecisionSource,
    goal: &str,
    observations: &[WorkspaceObservation],
    action_budget: usize,
    plan: &WorkspacePlan,
    report: &ImpactReport,
    guidance: Option<&str>,
    correction_operations_already_charged: bool,
    review_slots_used_before: usize,
) -> Result<WorkspacePlan, WorkspacePlanError> {
    if correction_operations_already_charged {
        decision_source.review_correction_impact_plan(
            goal,
            observations,
            plan,
            report,
            guidance,
            plan.operations().len(),
        )
    } else {
        decision_source.review_impact_plan(
            goal,
            observations,
            action_budget,
            plan,
            report,
            guidance,
            review_slots_used_before,
        )
    }
}

fn analyze_reviewed_plan(
    session: &TaskSession,
    task_id: Uuid,
    turn_id: Uuid,
    plan: &WorkspacePlan,
    expected_guidance: &Option<String>,
) -> Result<
    (
        crate::harness::impact::ImpactReport,
        BTreeMap<std::path::PathBuf, String>,
    ),
    WorkspacePlanError,
> {
    let targets = plan_mutation_targets(plan);
    let current_guidance = if targets.is_empty() {
        session.read_root_project_guidance(task_id)
    } else {
        session.read_project_guidance_for_targets(task_id, &targets)
    }
    .map_err(WorkspacePlanError::RootGuidanceRead)?;
    if &current_guidance != expected_guidance {
        return Err(WorkspacePlanError::GuidanceTargetsChanged);
    }
    analyze_plan(session, task_id, turn_id, plan).map_err(map_impact_error)
}

fn map_impact_error(error: ImpactAnalysisError) -> WorkspacePlanError {
    match error {
        ImpactAnalysisError::ConflictingEdits
        | ImpactAnalysisError::WorkspaceRead
        | ImpactAnalysisError::UnsupportedMutation
        | ImpactAnalysisError::TooManyFiles
        | ImpactAnalysisError::InvalidPreview
        | ImpactAnalysisError::StaleDuringAnalysis => WorkspacePlanError::InvalidOperation,
    }
}

/// Opt-in bounded repository retrieval followed by the existing guidance-aware planner.
///
/// Retrieval uses the running turn and is advisory only: it never changes workspace state or
/// execution authority. Stale and oversized sources are skipped and recorded in the bounded
/// context; unsafe task/turn or search failures fail before a plan is requested.
pub fn create_plan_with_repository_context(
    session: &TaskSession,
    task_id: Uuid,
    turn_id: Uuid,
    decision_source: &mut OllamaDecisionSource,
    goal: &str,
    observations: &[WorkspaceObservation],
    action_budget: usize,
) -> Result<WorkspacePlan, WorkspacePlanError> {
    let context = collect_repository_context(session, task_id, turn_id, goal)
        .map_err(|_| WorkspacePlanError::RepositoryContextFailed)?;
    decision_source.set_repository_context(context);
    let plan = create_plan_with_workspace_context(
        session,
        task_id,
        decision_source,
        goal,
        observations,
        action_budget,
    );
    decision_source.clear_repository_context();
    plan
}

fn plan_mutation_targets(plan: &WorkspacePlan) -> Vec<std::path::PathBuf> {
    plan.operations()
        .iter()
        .filter_map(workspace_mutation_target)
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Feeds plan operations through the existing bounded turn executor.
pub fn run_goal_turn_with_plan<D: BoundedDecisionSource + ?Sized>(
    session: &mut TaskSession,
    task_id: Uuid,
    turn_id: Uuid,
    goal: &str,
    max_actions: usize,
    plan: Result<WorkspacePlan, WorkspacePlanError>,
    control_source: &mut D,
) -> Result<GoalTurnResult, GoalTurnError> {
    run_goal_turn_with_plan_result(
        session,
        task_id,
        turn_id,
        goal,
        max_actions,
        plan,
        control_source,
        None,
    )
}

#[allow(clippy::too_many_arguments)] // Keeps the existing plan execution inputs explicit.
fn run_goal_turn_with_plan_result<D, E>(
    session: &mut TaskSession,
    task_id: Uuid,
    turn_id: Uuid,
    goal: &str,
    max_actions: usize,
    plan: Result<WorkspacePlan, E>,
    control_source: &mut D,
    permission_gate: Option<&mut ActionPermissionGate<'_>>,
) -> Result<GoalTurnResult, GoalTurnError>
where
    D: BoundedDecisionSource + ?Sized,
    E: fmt::Display,
{
    run_goal_turn_with_plan_and_revisions(
        session,
        task_id,
        turn_id,
        goal,
        max_actions,
        plan,
        None,
        control_source,
        permission_gate,
    )
}

/// Executes a model-reviewed impact-checked plan through the existing workspace operation path.
pub fn run_goal_turn_with_impact_checked_plan<D: BoundedDecisionSource + ?Sized>(
    session: &mut TaskSession,
    task_id: Uuid,
    turn_id: Uuid,
    goal: &str,
    max_actions: usize,
    plan: Result<ImpactCheckedPlan, WorkspacePlanError>,
    control_source: &mut D,
) -> Result<GoalTurnResult, GoalTurnError> {
    run_goal_turn_with_impact_checked_plan_and_gate(
        session,
        task_id,
        turn_id,
        goal,
        max_actions,
        plan,
        control_source,
        None,
    )
}

/// Runs an impact-checked plan through the same host permission gate as model-selected actions.
#[allow(clippy::too_many_arguments)] // Mirrors the existing planned-turn API plus its host gate.
pub(crate) fn run_goal_turn_with_impact_checked_plan_and_permission_gate<
    D: BoundedDecisionSource + ?Sized,
>(
    session: &mut TaskSession,
    task_id: Uuid,
    turn_id: Uuid,
    goal: &str,
    max_actions: usize,
    plan: Result<ImpactCheckedPlan, WorkspacePlanError>,
    control_source: &mut D,
    permission_gate: &mut ActionPermissionGate<'_>,
) -> Result<GoalTurnResult, GoalTurnError> {
    run_goal_turn_with_impact_checked_plan_and_gate(
        session,
        task_id,
        turn_id,
        goal,
        max_actions,
        plan,
        control_source,
        Some(permission_gate),
    )
}

#[allow(clippy::too_many_arguments)] // Keeps plan validation and host authorization in one path.
fn run_goal_turn_with_impact_checked_plan_and_gate<D: BoundedDecisionSource + ?Sized>(
    session: &mut TaskSession,
    task_id: Uuid,
    turn_id: Uuid,
    goal: &str,
    max_actions: usize,
    plan: Result<ImpactCheckedPlan, WorkspacePlanError>,
    control_source: &mut D,
    mut permission_gate: Option<&mut ActionPermissionGate<'_>>,
) -> Result<GoalTurnResult, GoalTurnError> {
    match plan {
        Ok(checked) => {
            let fresh = analyze_plan(session, task_id, turn_id, &checked.plan).is_ok_and(
                |(report, revisions)| {
                    report == checked.report && revisions == checked.expected_revisions
                },
            );
            let execution_plan = if fresh {
                Ok(checked.plan)
            } else {
                Err(WorkspacePlanError::InvalidOperation)
            };
            let revisions = fresh.then_some(&checked.expected_revisions);
            run_goal_turn_with_plan_and_revisions::<D, WorkspacePlanError>(
                session,
                task_id,
                turn_id,
                goal,
                max_actions,
                execution_plan,
                revisions,
                control_source,
                permission_gate.as_deref_mut(),
            )
        }
        Err(error) => run_goal_turn_with_plan_result(
            session,
            task_id,
            turn_id,
            goal,
            max_actions,
            Err(error),
            control_source,
            permission_gate,
        ),
    }
}

#[allow(clippy::too_many_arguments)] // Session ownership, plan bounds, revisions, and the existing control source stay explicit.
fn run_goal_turn_with_plan_and_revisions<D, E>(
    session: &mut TaskSession,
    task_id: Uuid,
    turn_id: Uuid,
    goal: &str,
    max_actions: usize,
    plan: Result<WorkspacePlan, E>,
    expected_revisions: Option<&BTreeMap<std::path::PathBuf, String>>,
    control_source: &mut D,
    permission_gate: Option<&mut ActionPermissionGate<'_>>,
) -> Result<GoalTurnResult, GoalTurnError>
where
    D: BoundedDecisionSource + ?Sized,
    E: fmt::Display,
{
    let operations = match plan {
        Ok(plan) => {
            let targets = plan_mutation_targets(&plan);
            if !targets.is_empty() {
                match session.read_project_guidance_for_targets(task_id, &targets) {
                    Ok(current_guidance) => {
                        let expected_guidance = plan.project_guidance_context();
                        if current_guidance.as_deref() != expected_guidance {
                            return Err(GoalTurnError::RootProjectGuidance(
                                crate::task_lifecycle::WorkspaceGuidanceReadError::GuidanceChanged,
                            ));
                        }
                        plan.into_actions()
                    }
                    Err(crate::task_lifecycle::WorkspaceGuidanceReadError::InvalidTargetPath) => {
                        vec![WorkspaceAction::Unsupported {
                            action: "planned mutation target is unsafe".to_owned(),
                        }]
                    }
                    Err(error) => return Err(GoalTurnError::RootProjectGuidance(error)),
                }
            } else {
                plan.into_actions()
            }
        }
        Err(error) => vec![WorkspaceAction::Unsupported {
            action: error.to_string(),
        }],
    };
    let revisions = operations
        .iter()
        .map(|action| {
            workspace_mutation_target(action)
                .and_then(|path| expected_revisions.and_then(|items| items.get(path)))
                .cloned()
        })
        .collect::<Vec<_>>();
    let mut source = PlanDecisionSource {
        operations: operations.into_iter(),
        expected_revisions: revisions.into_iter(),
        pending_revision: None,
        control_source,
    };

    super::turn::run_goal_turn_with_budget_and_extensions_and_gate(
        session,
        task_id,
        turn_id,
        goal,
        max_actions,
        &mut source,
        None,
        permission_gate,
    )
}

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
        None => super::turn::run_goal_turn_with_budget_and_extensions(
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

// The correction needs a plan decision, a workspace operation, a focused test rerun, and task
// control to complete and verify the repair.
const MIN_PROCESS_CORRECTION_ACTIONS: usize = 4;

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
    let initial_result = super::turn::run_goal_turn_with_budget_and_extensions(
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

fn last_correctable_process_failure(result: &GoalTurnResult) -> Option<&ProcessResult> {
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

pub(crate) fn process_test_verification(
    result: &GoalTurnResult,
    required_after_correction: bool,
    failed_test: Option<&ProcessResult>,
) -> ProcessTestVerificationStatus {
    if successful_test_follows_workspace_changes(result, failed_test) {
        return ProcessTestVerificationStatus::Passed;
    }
    if required_after_correction
        || result.observations().iter().any(|observation| {
            matches!(
                observation,
                WorkspaceObservation::ProcessFinished { result }
                    if result.profile == ProcessExecutionProfile::OfflineCargoTest
            )
        })
    {
        ProcessTestVerificationStatus::Failed
    } else {
        ProcessTestVerificationStatus::NotRequested
    }
}

pub(crate) fn stop_reason_after_test_verification(
    stop_reason: GoalTurnStopReason,
    test_verification: Option<ProcessTestVerificationStatus>,
) -> GoalTurnStopReason {
    if matches!(
        stop_reason,
        GoalTurnStopReason::Completed | GoalTurnStopReason::ActionCompleted
    ) && test_verification == Some(ProcessTestVerificationStatus::Failed)
    {
        GoalTurnStopReason::ActionFailed
    } else {
        stop_reason
    }
}

pub(crate) fn task_test_verification(
    session: &TaskSession,
    task_id: Uuid,
    current_turn_status: Option<ProcessTestVerificationStatus>,
) -> Option<ProcessTestVerificationStatus> {
    let task = session.get_task(task_id)?;
    let mut test_requested = false;
    let mut passed_after_latest_change = false;
    let mut workspace_revision = 0_u64;
    let mut requirements = TestVerificationRequirements::default();
    let activity = task.activity_history();
    for (index, event) in activity.iter().enumerate() {
        match event.summary() {
            TurnActivitySummary::OfflineCargoTestFinished {
                filter_hash,
                passed,
                retry_any_filter,
            } => {
                test_requested = true;
                if passed {
                    requirements.record_pass(filter_hash, workspace_revision);
                    passed_after_latest_change = requirements.is_satisfied(workspace_revision);
                } else {
                    passed_after_latest_change = false;
                    requirements.record_failure(filter_hash, retry_any_filter);
                }
            }
            TurnActivitySummary::ActionFailed {
                action: TurnActivityAction::OfflineCargoTest,
            } => {
                test_requested = true;
                passed_after_latest_change = false;
                requirements.require_full_suite();
            }
            TurnActivitySummary::ActionFailed {
                action: TurnActivityAction::OfflineReadOnlyExec,
            }
            | TurnActivitySummary::OfflineReadOnlyExecFinished { .. } => {}
            TurnActivitySummary::DirectoryCreated
            | TurnActivitySummary::FileCreated { .. }
            | TurnActivitySummary::TextReplaced { .. }
            | TurnActivitySummary::ExtensionCompleted => {
                workspace_revision = workspace_revision.saturating_add(1);
                if test_requested {
                    passed_after_latest_change = false;
                }
            }
            TurnActivitySummary::ActionFailed { .. } => {
                if test_requested {
                    workspace_revision = workspace_revision.saturating_add(1);
                    passed_after_latest_change = false;
                }
            }
            TurnActivitySummary::ProcessFinished { .. } => {
                let has_durable_test_summary = activity.get(index + 1).is_some_and(|next| {
                    next.turn_id() == event.turn_id()
                        && matches!(
                            next.summary(),
                            TurnActivitySummary::OfflineCargoTestFinished { .. }
                        )
                });
                if !has_durable_test_summary {
                    // Version 1 checkpoints kept only process success and byte counts. Treat that
                    // legacy evidence as unknown and require a fresh full-suite pass.
                    test_requested = true;
                    passed_after_latest_change = false;
                    requirements.require_full_suite();
                    workspace_revision = workspace_revision.saturating_add(1);
                }
            }
            TurnActivitySummary::FileRead { .. }
            | TurnActivitySummary::FileRangeRead { .. }
            | TurnActivitySummary::DirectoryListed { .. }
            | TurnActivitySummary::TextSearched { .. }
            | TurnActivitySummary::TreeTextSearched { .. }
            | TurnActivitySummary::Completed
            | TurnActivitySummary::Continued
            | TurnActivitySummary::BudgetExhausted { .. }
            | TurnActivitySummary::Cancelled => {}
        }
    }

    if current_turn_status == Some(ProcessTestVerificationStatus::Failed) {
        return Some(ProcessTestVerificationStatus::Failed);
    }
    if test_requested {
        Some(
            if passed_after_latest_change && requirements.is_satisfied(workspace_revision) {
                ProcessTestVerificationStatus::Passed
            } else {
                ProcessTestVerificationStatus::Failed
            },
        )
    } else {
        current_turn_status
    }
}

#[derive(Default)]
struct TestVerificationRequirements {
    any_filter: bool,
    any_filter_passed_revision: Option<u64>,
    failed_filters: BTreeMap<[u8; 32], Option<u64>>,
    full_suite: bool,
    full_suite_passed_revision: Option<u64>,
}

impl TestVerificationRequirements {
    fn record_failure(&mut self, filter_hash: Option<[u8; 32]>, retry_any_filter: bool) {
        if self.full_suite {
            self.full_suite_passed_revision = None;
        }
        if retry_any_filter {
            self.any_filter = true;
            self.any_filter_passed_revision = None;
        } else if let Some(filter_hash) = filter_hash {
            self.failed_filters.insert(filter_hash, None);
        } else {
            self.full_suite = true;
            self.full_suite_passed_revision = None;
        }
    }

    fn record_pass(&mut self, filter_hash: Option<[u8; 32]>, workspace_revision: u64) {
        if self.any_filter {
            self.any_filter_passed_revision = Some(workspace_revision);
        }
        if let Some(filter_hash) = filter_hash {
            if let Some(passed_revision) = self.failed_filters.get_mut(&filter_hash) {
                *passed_revision = Some(workspace_revision);
            }
        } else {
            if self.full_suite {
                self.full_suite_passed_revision = Some(workspace_revision);
            }
            for passed_revision in self.failed_filters.values_mut() {
                *passed_revision = Some(workspace_revision);
            }
        }
    }

    fn require_full_suite(&mut self) {
        self.full_suite = true;
        self.full_suite_passed_revision = None;
    }

    fn is_satisfied(&self, workspace_revision: u64) -> bool {
        (!self.any_filter || self.any_filter_passed_revision == Some(workspace_revision))
            && self
                .failed_filters
                .values()
                .all(|passed_revision| *passed_revision == Some(workspace_revision))
            && (!self.full_suite || self.full_suite_passed_revision == Some(workspace_revision))
    }
}

fn successful_test_follows_workspace_changes(
    result: &GoalTurnResult,
    failed_test: Option<&ProcessResult>,
) -> bool {
    if !matches!(
        result.stop_reason(),
        GoalTurnStopReason::Completed | GoalTurnStopReason::ActionCompleted
    ) {
        return false;
    }
    let Some((test_index, process_result)) = result
        .observations()
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, observation)| match observation {
            WorkspaceObservation::ProcessFinished { result }
                if result.profile == ProcessExecutionProfile::OfflineCargoTest =>
            {
                Some((index, result))
            }
            _ => None,
        })
    else {
        return false;
    };
    let ran_complete_test = process_result.succeeded()
        && process_result.tests_ran
        && process_result.executed_tests.is_some_and(|count| count > 0);
    let filter_matches = failed_test.is_none_or(|failure| {
        matches!(failure.outcome, ProcessOutcome::NoTestsMatched)
            || process_result.test_filter.is_none()
            || process_result.test_filter == failure.test_filter
    });
    let later_workspace_change =
        result
            .observations()
            .iter()
            .enumerate()
            .any(|(index, observation)| {
                index > test_index
                    && matches!(
                        observation,
                        WorkspaceObservation::DirectoryCreated { .. }
                            | WorkspaceObservation::FileCreated { .. }
                            | WorkspaceObservation::TextReplaced { .. }
                            | WorkspaceObservation::PatchApplied { .. }
                    )
            });
    ran_complete_test && filter_matches && !later_workspace_change
}

/// The outcome of the test evidence carried by a process-correction flow.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessTestVerificationStatus {
    /// No offline Cargo operation was requested in the turn.
    NotRequested,
    /// A requested test failed, was incomplete, ran no tests, or had no later passing rerun.
    Failed,
    /// A complete successful test ran after the last workspace mutation.
    Passed,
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
fn fail_correction_task(
    session: &mut TaskSession,
    task_id: Uuid,
    correction_turn_id: Option<Uuid>,
) -> io::Result<()> {
    if let Some(turn_id) = correction_turn_id {
        let task = session
            .get_task(task_id)
            .ok_or_else(|| io::Error::other("task was not found in its session"))?;
        if task
            .get_turn(turn_id)
            .is_some_and(|turn| turn.state() == TurnState::Running)
        {
            session
                .complete_turn(
                    task_id,
                    turn_id,
                    TurnOutcome::Failure {
                        detail: "correction execution failed".to_owned(),
                    },
                )
                .map_err(io::Error::other)?;
        }
    }
    let task = session
        .get_task_mut(task_id)
        .ok_or_else(|| io::Error::other("task was not found in its session"))?;
    if task.state() == TaskState::Running {
        task.transition(TaskState::Failed)
            .map_err(io::Error::other)?;
    }
    Ok(())
}

fn create_follow_up_turn(session: &mut TaskSession, task_id: Uuid) -> io::Result<Uuid> {
    let task = session
        .get_task_mut(task_id)
        .ok_or_else(|| io::Error::other("task was not found in its session"))?;
    let turn_id = task.create_turn().map_err(io::Error::other)?;
    task.transition_turn(turn_id, TurnState::Running)
        .map_err(io::Error::other)?;
    Ok(turn_id)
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

fn finish_completion_without_correction(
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

struct PlanDecisionSource<'a, D: ?Sized> {
    operations: std::vec::IntoIter<WorkspaceAction>,
    expected_revisions: std::vec::IntoIter<Option<String>>,
    pending_revision: Option<Option<String>>,
    control_source: &'a mut D,
}

impl<D: BoundedDecisionSource + ?Sized> BoundedDecisionSource for PlanDecisionSource<'_, D> {
    fn choose_action(
        &mut self,
        goal: &str,
        observations: &[WorkspaceObservation],
    ) -> WorkspaceAction {
        match self.operations.next() {
            Some(action) => {
                self.pending_revision = Some(self.expected_revisions.next().unwrap_or(None));
                if is_registered_workspace_operation(&action) {
                    action
                } else {
                    unsupported_action(action)
                }
            }
            None => {
                self.pending_revision = Some(None);
                match self.control_source.choose_action(goal, observations) {
                    action @ (WorkspaceAction::Complete { .. }
                    | WorkspaceAction::Continue
                    | WorkspaceAction::Cancel) => action,
                    action => unsupported_action(action),
                }
            }
        }
    }

    fn expected_file_revision(&mut self, _action: &WorkspaceAction) -> Option<String> {
        self.pending_revision.take().flatten()
    }
}

fn is_registered_workspace_operation(action: &WorkspaceAction) -> bool {
    matches!(
        action,
        WorkspaceAction::OfflineCargoTest { .. }
            | WorkspaceAction::ReadFile { .. }
            | WorkspaceAction::ReadRange { .. }
            | WorkspaceAction::ListDirectory { .. }
            | WorkspaceAction::CreateDirectory { .. }
            | WorkspaceAction::SearchText { .. }
            | WorkspaceAction::SearchTreeText { .. }
            | WorkspaceAction::CreateFile { .. }
            | WorkspaceAction::ReplaceText { .. }
            | WorkspaceAction::ApplyPatch { .. }
    ) && workspace_operations()
        .iter()
        .any(|operation| operation.name() == workspace_action_name(action))
}

fn unsupported_action(action: WorkspaceAction) -> WorkspaceAction {
    match action {
        WorkspaceAction::Unsupported { .. } => action,
        action => WorkspaceAction::Unsupported {
            action: workspace_action_name(&action).to_owned(),
        },
    }
}

#[cfg(test)]
#[path = "planned_tests/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "planned_tests/correction_error_lifecycle.rs"]
mod correction_error_lifecycle_tests;

#[cfg(test)]
#[path = "planned_tests/task_test_verification.rs"]
mod task_test_verification_tests;

#[cfg(test)]
#[path = "planned_tests/offline_read_only_exec_profile_routing.rs"]
mod offline_read_only_exec_profile_routing_tests;
