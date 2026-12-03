use super::turn::ActionPermissionGate;
#[path = "test_verification.rs"]
mod test_verification;
#[cfg(test)]
use self::test_verification::successful_test_follows_workspace_changes;
pub use self::test_verification::ProcessTestVerificationStatus;
pub(crate) use self::test_verification::{
    process_test_verification, stop_reason_after_test_verification, task_test_verification,
};
use super::{
    workspace_action_name, workspace_mutation_target, BoundedDecisionSource, GoalTurnError,
    GoalTurnResult, WorkspaceAction, WorkspaceObservation,
};
use crate::brain::{WorkspacePlan, WorkspacePlanError};
use crate::contracts::goal_turn::{task_cancellation_requested, DecisionSelection};
use crate::harness::impact::{analyze_plan, ImpactCheckedPlan};
use crate::task_lifecycle::{TaskSession, TaskState, TurnOutcome, TurnState};
use crate::tools::registry::workspace_operations;
use std::collections::BTreeMap;
use std::fmt;
use std::io;
use uuid::Uuid;

#[path = "planned/planning.rs"]
mod planning;
use self::planning::plan_mutation_targets;
pub(crate) use self::planning::review_existing_impact_plan;
pub use self::planning::{
    create_impact_checked_plan, create_plan_with_repository_context,
    create_plan_with_workspace_context,
};

#[path = "planned/completion_correction.rs"]
mod completion_correction;
#[cfg(test)]
use self::completion_correction::finish_completion_without_correction;
pub(crate) use self::completion_correction::run_goal_turn_with_impact_checked_completion_correction_and_permission_gate;
pub use self::completion_correction::{
    run_goal_turn_with_completion_correction,
    run_goal_turn_with_impact_checked_completion_correction, CompletionCorrectionError,
    CompletionCorrectionResult,
};

#[path = "planned/process_failure_correction.rs"]
mod process_failure_correction;
use self::process_failure_correction::{
    last_correctable_process_failure, MIN_PROCESS_CORRECTION_ACTIONS,
};
pub use self::process_failure_correction::{
    run_goal_turn_with_process_failure_correction, ProcessFailureCorrectionError,
    ProcessFailureCorrectionResult,
};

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
                        plan.into_selections()
                    }
                    Err(crate::task_lifecycle::WorkspaceGuidanceReadError::InvalidTargetPath) => {
                        vec![DecisionSelection {
                            action: WorkspaceAction::Unsupported {
                                action: "planned mutation target is unsafe".to_owned(),
                            },
                            tool_call_id: None,
                        }]
                    }
                    Err(error) => return Err(GoalTurnError::RootProjectGuidance(error)),
                }
            } else {
                plan.into_selections()
            }
        }
        Err(error) => vec![DecisionSelection {
            action: WorkspaceAction::Unsupported {
                action: error.to_string(),
            },
            tool_call_id: None,
        }],
    };
    let revisions = operations
        .iter()
        .map(|action| {
            workspace_mutation_target(&action.action)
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

struct PlanDecisionSource<'a, D: ?Sized> {
    operations: std::vec::IntoIter<DecisionSelection>,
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
        self.choose_action_with_metadata(goal, observations, None, None)
            .action
    }

    fn choose_action_with_metadata(
        &mut self,
        goal: &str,
        observations: &[WorkspaceObservation],
        guidance: Option<&str>,
        cancellation: Option<&std::sync::atomic::AtomicBool>,
    ) -> DecisionSelection {
        if task_cancellation_requested(cancellation) {
            return DecisionSelection {
                action: WorkspaceAction::Cancel,
                tool_call_id: None,
            };
        }
        let selection = match self.operations.next() {
            Some(mut selection) => {
                self.pending_revision = Some(self.expected_revisions.next().unwrap_or(None));
                if is_registered_workspace_operation(&selection.action) {
                    selection
                } else {
                    selection.action = unsupported_action(selection.action);
                    selection.tool_call_id = None;
                    selection
                }
            }
            None => {
                self.pending_revision = Some(None);
                let mut selection = self.control_source.choose_action_with_metadata(
                    goal,
                    observations,
                    guidance,
                    cancellation,
                );
                if matches!(
                    &selection.action,
                    WorkspaceAction::Complete { .. }
                        | WorkspaceAction::Continue
                        | WorkspaceAction::Cancel
                ) {
                    selection
                } else {
                    selection.action = unsupported_action(selection.action);
                    selection.tool_call_id = None;
                    selection
                }
            }
        };
        if task_cancellation_requested(cancellation) {
            DecisionSelection {
                action: WorkspaceAction::Cancel,
                tool_call_id: None,
            }
        } else {
            selection
        }
    }

    fn choose_action_with_root_project_guidance(
        &mut self,
        goal: &str,
        observations: &[WorkspaceObservation],
        guidance: Option<&str>,
    ) -> WorkspaceAction {
        self.choose_action_with_metadata(goal, observations, guidance, None)
            .action
    }

    fn choose_action_with_cancellation(
        &mut self,
        goal: &str,
        observations: &[WorkspaceObservation],
        guidance: Option<&str>,
        cancellation: Option<&std::sync::atomic::AtomicBool>,
    ) -> WorkspaceAction {
        self.choose_action_with_metadata(goal, observations, guidance, cancellation)
            .action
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
