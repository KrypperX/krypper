//! Interprets test-run evidence from a turn and its retained task history.

use super::super::{GoalTurnResult, GoalTurnStopReason, WorkspaceObservation};
use crate::task_lifecycle::{TaskSession, TurnActivityAction, TurnActivitySummary};
use crate::{ProcessExecutionProfile, ProcessOutcome, ProcessResult};
use std::collections::BTreeMap;
use uuid::Uuid;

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
    let mut restored_through = session.restored_activity_position(task_id);
    for (index, event) in activity.iter().enumerate() {
        // Restoring proves directory identity, not that the test inputs are unchanged.
        // Advance the evidence revision at the boundary without clearing failed-filter obligations.
        if restored_through.is_some_and(|position| event.sequence() > position) {
            restored_through = None;
            workspace_revision = workspace_revision.saturating_add(1);
            passed_after_latest_change = false;
        }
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

    if restored_through.is_some() {
        passed_after_latest_change = false;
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

pub(super) fn successful_test_follows_workspace_changes(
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
