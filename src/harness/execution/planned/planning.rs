use super::{workspace_mutation_target, WorkspaceObservation};
use crate::brain::{OllamaDecisionSource, WorkspacePlan, WorkspacePlanError};
use crate::harness::context::collect_repository_context;
use crate::harness::impact::{
    analyze_plan, ImpactAnalysisError, ImpactCheckedPlan, ImpactCoverage, ImpactReport,
    PublicApiStatus,
};
use crate::task_lifecycle::TaskSession;
use std::collections::{BTreeMap, BTreeSet};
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

pub(super) fn plan_mutation_targets(plan: &WorkspacePlan) -> Vec<std::path::PathBuf> {
    plan.operations()
        .iter()
        .filter_map(workspace_mutation_target)
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}
