use super::super::ExtensionApprovalGate;
use super::{
    cancel_turn, execute_with_extensions, finish_turn, summarize_observation_activity,
    workspace_mutation_target, ActionExecution, ActionPermissionGate, BoundedDecisionSource,
    GoalTurnError, GoalTurnResult, GoalTurnStopReason, TaskSession, TurnActivitySummary,
    TurnCompletionData, TurnExtensions, TurnOutcome, Uuid,
};

#[allow(clippy::too_many_arguments)] // Keeps the shared execution inputs visible at the dispatch boundary.
pub(super) fn run_goal_turn_with_budget_and_gate<D: BoundedDecisionSource + ?Sized>(
    session: &mut TaskSession,
    task_id: Uuid,
    turn_id: Uuid,
    goal: &str,
    max_actions: usize,
    decision_source: &mut D,
    extensions: Option<&TurnExtensions<'_>>,
    mut permission_gate: Option<&mut ActionPermissionGate<'_>>,
    mut extension_approval: Option<&mut ExtensionApprovalGate<'_>>,
) -> Result<GoalTurnResult, GoalTurnError> {
    session
        .validate_running_turn(task_id, turn_id)
        .map_err(GoalTurnError::WorkspaceRead)?;

    let mut observations = Vec::new();
    let mut activity = Vec::new();
    let mut actions_taken = 0;
    let needs_root_project_guidance = decision_source.needs_root_project_guidance();
    let root_project_guidance = if needs_root_project_guidance && max_actions > 0 {
        session
            .read_root_project_guidance(task_id)
            .map_err(GoalTurnError::RootProjectGuidance)?
    } else {
        None
    };
    while actions_taken < max_actions {
        if session.task_cancellation_requested(task_id) {
            return cancel_turn(
                session,
                task_id,
                turn_id,
                observations,
                activity,
                actions_taken,
            );
        }
        let mut decision_guidance = root_project_guidance.clone();
        let action = loop {
            let action = if needs_root_project_guidance {
                decision_source.choose_action_with_root_project_guidance(
                    goal,
                    &observations,
                    decision_guidance.as_deref(),
                )
            } else {
                decision_source.choose_action(goal, &observations)
            };
            actions_taken += 1;

            if needs_root_project_guidance {
                if let Some(target) = workspace_mutation_target(&action) {
                    let applicable_guidance = match session
                        .read_project_guidance_for_targets(task_id, std::slice::from_ref(target))
                    {
                        Ok(guidance) => guidance,
                        Err(
                            crate::task_lifecycle::WorkspaceGuidanceReadError::InvalidTargetPath,
                        ) => break action,
                        Err(error) => {
                            return Err(GoalTurnError::RootProjectGuidance(error));
                        }
                    };
                    if applicable_guidance != decision_guidance {
                        if !decision_source.discard_unexecuted_action(&action) {
                            return Err(GoalTurnError::UnsupportedAction {
                                action: "could not record discarded model proposal".to_owned(),
                            });
                        }
                        if actions_taken == max_actions {
                            activity.push(TurnActivitySummary::BudgetExhausted {
                                actions: actions_taken,
                            });
                            return finish_turn(
                                session,
                                task_id,
                                turn_id,
                                observations,
                                TurnCompletionData {
                                    activity,
                                    actions_taken,
                                    stop_reason: GoalTurnStopReason::ActionBudgetExhausted,
                                    outcome: TurnOutcome::Failure {
                                        detail: format!(
                                            "action budget exhausted after {actions_taken} actions"
                                        ),
                                    },
                                },
                            );
                        }
                        decision_guidance = applicable_guidance;
                        continue;
                    }
                }
            }
            break action;
        };
        if session.task_cancellation_requested(task_id) {
            return cancel_turn(
                session,
                task_id,
                turn_id,
                observations,
                activity,
                actions_taken,
            );
        }
        let expected_revision = decision_source.expected_file_revision(&action);
        match execute_with_extensions(
            session,
            task_id,
            turn_id,
            &action,
            extensions,
            expected_revision.as_deref(),
            permission_gate.as_deref_mut(),
            extension_approval.as_deref_mut(),
        )? {
            ActionExecution::Complete(result) => {
                activity.push(TurnActivitySummary::Completed);
                return finish_turn(
                    session,
                    task_id,
                    turn_id,
                    observations,
                    TurnCompletionData {
                        activity,
                        actions_taken,
                        stop_reason: GoalTurnStopReason::Completed,
                        outcome: TurnOutcome::Success { result },
                    },
                );
            }
            ActionExecution::Continue => {
                activity.push(TurnActivitySummary::Continued);
                if actions_taken == max_actions {
                    activity.push(TurnActivitySummary::BudgetExhausted {
                        actions: actions_taken,
                    });
                    return finish_turn(
                        session,
                        task_id,
                        turn_id,
                        observations,
                        TurnCompletionData {
                            activity,
                            actions_taken,
                            stop_reason: GoalTurnStopReason::ActionBudgetExhausted,
                            outcome: TurnOutcome::Failure {
                                detail: format!(
                                    "action budget exhausted after {actions_taken} actions"
                                ),
                            },
                        },
                    );
                }
                return finish_turn(
                    session,
                    task_id,
                    turn_id,
                    observations,
                    TurnCompletionData {
                        activity,
                        actions_taken,
                        stop_reason: GoalTurnStopReason::Continued,
                        outcome: TurnOutcome::Success {
                            result: "continued".to_owned(),
                        },
                    },
                );
            }
            ActionExecution::Cancel => {
                return cancel_turn(
                    session,
                    task_id,
                    turn_id,
                    observations,
                    activity,
                    actions_taken,
                );
            }
            ActionExecution::Observation(observation) => {
                activity.extend(summarize_observation_activity(&observation));
                observations.push(observation);
                if session.task_cancellation_requested(task_id) {
                    return cancel_turn(
                        session,
                        task_id,
                        turn_id,
                        observations,
                        activity,
                        actions_taken,
                    );
                }
            }
            ActionExecution::Failed { observation, error } => {
                let detail = error.to_string();
                activity.extend(summarize_observation_activity(&observation));
                observations.push(observation);
                if session.task_cancellation_requested(task_id) {
                    return cancel_turn(
                        session,
                        task_id,
                        turn_id,
                        observations,
                        activity,
                        actions_taken,
                    );
                }
                return finish_turn(
                    session,
                    task_id,
                    turn_id,
                    observations,
                    TurnCompletionData {
                        activity,
                        actions_taken,
                        stop_reason: GoalTurnStopReason::ActionFailed,
                        outcome: TurnOutcome::Failure { detail },
                    },
                );
            }
        }
    }

    activity.push(TurnActivitySummary::BudgetExhausted {
        actions: actions_taken,
    });
    finish_turn(
        session,
        task_id,
        turn_id,
        observations,
        TurnCompletionData {
            activity,
            actions_taken,
            stop_reason: GoalTurnStopReason::ActionBudgetExhausted,
            outcome: TurnOutcome::Failure {
                detail: format!("action budget exhausted after {actions_taken} actions"),
            },
        },
    )
}
