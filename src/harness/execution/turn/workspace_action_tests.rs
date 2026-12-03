use super::run_goal_turn_with_budget_and_extensions;
use crate::contracts::goal_turn::{
    BoundedDecisionSource, DecisionSelection, GoalTurnError, GoalTurnStopReason, WorkspaceAction,
    WorkspaceObservation,
};
use crate::task_lifecycle::{
    TaskSession, TaskState, TurnActivitySummary, TurnOutcome, TurnState, WorkspaceReadError,
    WorkspaceReplaceError, WorkspaceSearchLocation,
};
use crate::tools::permission_policy::PermissionMode;
use crate::{OfflineCargoPolicy, ProcessOutcome, ProcessResult, ToolCallId};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use uuid::Uuid;

struct ScriptedDecisions {
    actions: VecDeque<WorkspaceAction>,
    expected_revision: Option<String>,
}

impl BoundedDecisionSource for ScriptedDecisions {
    fn choose_action(
        &mut self,
        _goal: &str,
        _observations: &[WorkspaceObservation],
    ) -> WorkspaceAction {
        self.actions
            .pop_front()
            .expect("scripted action is available")
    }

    fn expected_file_revision(&mut self, action: &WorkspaceAction) -> Option<String> {
        match action {
            WorkspaceAction::ReplaceText { .. } | WorkspaceAction::ApplyPatch { .. } => {
                self.expected_revision.clone()
            }
            _ => None,
        }
    }
}

fn running_turn(workspace: &Path) -> (TaskSession, Uuid, Uuid) {
    let mut session = TaskSession::new_in_workspace(workspace).expect("workspace session");
    let task_id = session.create_task("workspace action test").id();
    let task = session.get_task_mut(task_id).expect("task");
    task.transition(TaskState::Running).expect("running task");
    let turn_id = task.create_turn().expect("turn");
    task.transition_turn(turn_id, TurnState::Running)
        .expect("running turn");
    (session, task_id, turn_id)
}

fn decisions(actions: impl IntoIterator<Item = WorkspaceAction>) -> ScriptedDecisions {
    ScriptedDecisions {
        actions: actions.into_iter().collect(),
        expected_revision: None,
    }
}

struct CancellationAwareDecision {
    cancellation_seen: bool,
}

impl BoundedDecisionSource for CancellationAwareDecision {
    fn choose_action(
        &mut self,
        _goal: &str,
        _observations: &[WorkspaceObservation],
    ) -> WorkspaceAction {
        panic!("Harness should pass the task cancellation signal")
    }

    fn choose_action_with_cancellation(
        &mut self,
        _goal: &str,
        _observations: &[WorkspaceObservation],
        _guidance: Option<&str>,
        cancellation: Option<&AtomicBool>,
    ) -> WorkspaceAction {
        self.cancellation_seen = cancellation.is_some();
        cancellation
            .expect("task cancellation signal")
            .store(true, Ordering::SeqCst);
        WorkspaceAction::CreateFile {
            path: PathBuf::from("must-not-be-created.txt"),
            contents: "cancelled".to_owned(),
        }
    }
}

struct MetadataDecisions {
    selections: VecDeque<DecisionSelection>,
    discarded: Vec<WorkspaceAction>,
}

impl MetadataDecisions {
    fn new(selections: impl IntoIterator<Item = DecisionSelection>) -> Self {
        Self {
            selections: selections.into_iter().collect(),
            discarded: Vec::new(),
        }
    }

    fn take_selection(&mut self) -> DecisionSelection {
        self.selections
            .pop_front()
            .expect("scripted selection is available")
    }
}

impl BoundedDecisionSource for MetadataDecisions {
    fn choose_action(
        &mut self,
        _goal: &str,
        _observations: &[WorkspaceObservation],
    ) -> WorkspaceAction {
        self.take_selection().action
    }

    fn choose_action_with_metadata(
        &mut self,
        _goal: &str,
        _observations: &[WorkspaceObservation],
        _guidance: Option<&str>,
        _cancellation: Option<&AtomicBool>,
    ) -> DecisionSelection {
        self.take_selection()
    }

    fn discard_unexecuted_action(&mut self, action: &WorkspaceAction) -> bool {
        self.discarded.push(action.clone());
        true
    }
}

fn selection(action: WorkspaceAction, call_id: &str) -> DecisionSelection {
    DecisionSelection {
        action,
        tool_call_id: Some(ToolCallId::parse(call_id).unwrap()),
    }
}

struct CancellingMetadataDecision;

impl BoundedDecisionSource for CancellingMetadataDecision {
    fn choose_action(
        &mut self,
        _goal: &str,
        _observations: &[WorkspaceObservation],
    ) -> WorkspaceAction {
        panic!("Harness should request metadata from this decision source")
    }

    fn choose_action_with_metadata(
        &mut self,
        _goal: &str,
        _observations: &[WorkspaceObservation],
        _guidance: Option<&str>,
        cancellation: Option<&AtomicBool>,
    ) -> DecisionSelection {
        cancellation
            .expect("task cancellation signal")
            .store(true, Ordering::SeqCst);
        selection(
            WorkspaceAction::CreateFile {
                path: PathBuf::from("must-not-be-created.txt"),
                contents: "cancelled".to_owned(),
            },
            "call-cancelled-before-dispatch",
        )
    }
}

struct CancellingSecondMetadataDecision {
    selections: VecDeque<DecisionSelection>,
    decisions: usize,
}

impl CancellingSecondMetadataDecision {
    fn take_selection(&mut self, cancellation: Option<&AtomicBool>) -> DecisionSelection {
        if self.decisions == 1 {
            cancellation
                .expect("task cancellation signal")
                .store(true, Ordering::SeqCst);
        }
        self.decisions += 1;
        self.selections
            .pop_front()
            .expect("scripted selection is available")
    }
}

impl BoundedDecisionSource for CancellingSecondMetadataDecision {
    fn choose_action(
        &mut self,
        _goal: &str,
        _observations: &[WorkspaceObservation],
    ) -> WorkspaceAction {
        self.take_selection(None).action
    }

    fn choose_action_with_cancellation(
        &mut self,
        _goal: &str,
        _observations: &[WorkspaceObservation],
        _guidance: Option<&str>,
        cancellation: Option<&AtomicBool>,
    ) -> WorkspaceAction {
        self.take_selection(cancellation).action
    }

    fn choose_action_with_metadata(
        &mut self,
        _goal: &str,
        _observations: &[WorkspaceObservation],
        _guidance: Option<&str>,
        cancellation: Option<&AtomicBool>,
    ) -> DecisionSelection {
        self.take_selection(cancellation)
    }
}

struct ChangingGuidanceDecisions {
    selections: VecDeque<DecisionSelection>,
    guidance_file: PathBuf,
    selection_count: usize,
    discarded: Vec<WorkspaceAction>,
}

impl ChangingGuidanceDecisions {
    fn take_selection(&mut self) -> DecisionSelection {
        let selection = self
            .selections
            .pop_front()
            .expect("scripted guidance selection is available");
        if self.selection_count == 0 {
            fs::write(&self.guidance_file, "updated guidance").unwrap();
        }
        self.selection_count += 1;
        selection
    }
}

impl BoundedDecisionSource for ChangingGuidanceDecisions {
    fn choose_action(
        &mut self,
        _goal: &str,
        _observations: &[WorkspaceObservation],
    ) -> WorkspaceAction {
        self.take_selection().action
    }

    fn choose_action_with_metadata(
        &mut self,
        _goal: &str,
        _observations: &[WorkspaceObservation],
        _guidance: Option<&str>,
        _cancellation: Option<&AtomicBool>,
    ) -> DecisionSelection {
        self.take_selection()
    }

    fn needs_root_project_guidance(&self) -> bool {
        true
    }

    fn discard_unexecuted_action(&mut self, action: &WorkspaceAction) -> bool {
        self.discarded.push(action.clone());
        true
    }
}

#[test]
fn cancellation_during_decision_prevents_the_returned_workspace_action() {
    let workspace = crate::test_support::TempDir::with_prefix("cancel-decision-before-dispatch-");
    let (mut session, task_id, turn_id) = running_turn(workspace.path());
    session
        .set_task_permission_mode(task_id, PermissionMode::Ask, false)
        .expect("task cancellation signal");
    let mut decisions = CancellationAwareDecision {
        cancellation_seen: false,
    };

    let result = run_goal_turn_with_budget_and_extensions(
        &mut session,
        task_id,
        turn_id,
        "cancel while selecting an action",
        1,
        &mut decisions,
        None,
    )
    .expect("cancelled turn result");

    assert!(decisions.cancellation_seen);
    assert_eq!(result.stop_reason(), GoalTurnStopReason::Cancelled);
    assert_eq!(result.outcome(), None);
    assert!(!workspace.path().join("must-not-be-created.txt").exists());
}

#[test]
fn cancellation_after_selection_before_dispatch_discards_the_selected_call_id() {
    let workspace =
        crate::test_support::TempDir::with_prefix("cancel-selected-call-before-dispatch-");
    let (mut session, task_id, turn_id) = running_turn(workspace.path());
    session
        .set_task_permission_mode(task_id, PermissionMode::Ask, false)
        .expect("task cancellation signal");
    let mut decisions = CancellingMetadataDecision;

    let result = run_goal_turn_with_budget_and_extensions(
        &mut session,
        task_id,
        turn_id,
        "cancel after selecting an action",
        1,
        &mut decisions,
        None,
    )
    .expect("cancelled turn result");

    assert_eq!(result.stop_reason(), GoalTurnStopReason::Cancelled);
    assert!(!workspace.path().join("must-not-be-created.txt").exists());
    let activity = session.get_task(task_id).unwrap().activity_history();
    assert_eq!(activity.len(), 1);
    assert_eq!(activity[0].summary(), TurnActivitySummary::Cancelled);
    assert!(activity[0].tool_call_id().is_none());
}

#[test]
fn cancellation_keeps_prior_executed_call_id_and_clears_the_cancelled_selection() {
    let workspace = crate::test_support::TempDir::with_prefix("cancel-after-correlated-action-");
    let (mut session, task_id, turn_id) = running_turn(workspace.path());
    session
        .set_task_permission_mode(task_id, PermissionMode::Ask, false)
        .expect("task cancellation signal");
    let mut decisions = CancellingSecondMetadataDecision {
        selections: VecDeque::from([
            selection(
                WorkspaceAction::CreateFile {
                    path: PathBuf::from("first.txt"),
                    contents: "first".to_owned(),
                },
                "call-executed",
            ),
            selection(
                WorkspaceAction::CreateFile {
                    path: PathBuf::from("must-not-be-created.txt"),
                    contents: "cancelled".to_owned(),
                },
                "call-cancelled-before-dispatch",
            ),
        ]),
        decisions: 0,
    };

    let result = run_goal_turn_with_budget_and_extensions(
        &mut session,
        task_id,
        turn_id,
        "cancel after one completed workspace action",
        2,
        &mut decisions,
        None,
    )
    .expect("cancelled turn result");

    assert_eq!(result.stop_reason(), GoalTurnStopReason::Cancelled);
    assert_eq!(
        fs::read_to_string(workspace.path().join("first.txt")).unwrap(),
        "first"
    );
    assert!(!workspace.path().join("must-not-be-created.txt").exists());
    let activity = session.get_task(task_id).unwrap().activity_history();
    assert_eq!(activity.len(), 2);
    assert_eq!(
        activity[0].summary(),
        TurnActivitySummary::FileCreated {
            bytes_written: "first".len(),
        }
    );
    assert_eq!(
        activity[0].tool_call_id().map(ToolCallId::as_str),
        Some("call-executed")
    );
    assert_eq!(activity[1].summary(), TurnActivitySummary::Cancelled);
    assert!(activity[1].tool_call_id().is_none());
}

#[test]
fn discarded_guidance_proposal_does_not_leave_its_call_id_in_history() {
    let workspace = crate::test_support::TempDir::with_prefix("discard-guidance-call-id-");
    let guidance_file = workspace.path().join("AGENTS.md");
    fs::write(&guidance_file, "initial guidance").unwrap();
    let (mut session, task_id, turn_id) = running_turn(workspace.path());
    let discarded_action = WorkspaceAction::CreateFile {
        path: PathBuf::from("discarded-proposal.txt"),
        contents: "discarded".to_owned(),
    };
    let mut decisions = ChangingGuidanceDecisions {
        selections: VecDeque::from([
            selection(discarded_action.clone(), "call-discarded"),
            selection(
                WorkspaceAction::Complete {
                    result: "completed after guidance refresh".to_owned(),
                },
                "call-kept",
            ),
        ]),
        guidance_file,
        selection_count: 0,
        discarded: Vec::new(),
    };

    let result = run_goal_turn_with_budget_and_extensions(
        &mut session,
        task_id,
        turn_id,
        "respect current project guidance",
        2,
        &mut decisions,
        None,
    )
    .expect("turn completes after the discarded proposal");

    assert_eq!(result.stop_reason(), GoalTurnStopReason::Completed);
    assert_eq!(decisions.selection_count, 2);
    assert_eq!(decisions.discarded, [discarded_action]);
    assert!(!workspace.path().join("discarded-proposal.txt").exists());
    let activity = session.get_task(task_id).unwrap().activity_history();
    assert_eq!(activity.len(), 1);
    assert_eq!(activity[0].summary(), TurnActivitySummary::Completed);
    assert_eq!(
        activity[0].tool_call_id().map(ToolCallId::as_str),
        Some("call-kept")
    );
}

#[test]
fn complete_and_continue_summaries_keep_the_selected_call_id() {
    for (action, expected_summary, expected_stop) in [
        (
            WorkspaceAction::Complete {
                result: "private completion".to_owned(),
            },
            TurnActivitySummary::Completed,
            GoalTurnStopReason::Completed,
        ),
        (
            WorkspaceAction::Continue,
            TurnActivitySummary::Continued,
            GoalTurnStopReason::Continued,
        ),
    ] {
        let workspace = crate::test_support::TempDir::with_prefix("terminal-call-id-summary-");
        let (mut session, task_id, turn_id) = running_turn(workspace.path());
        let mut decisions = MetadataDecisions::new([selection(action, "call-terminal")]);

        let result = run_goal_turn_with_budget_and_extensions(
            &mut session,
            task_id,
            turn_id,
            "finish this bounded turn",
            2,
            &mut decisions,
            None,
        )
        .expect("terminal turn result");

        assert_eq!(result.stop_reason(), expected_stop);
        let activity = session.get_task(task_id).unwrap().activity_history();
        assert_eq!(activity.len(), 1);
        assert_eq!(activity[0].summary(), expected_summary);
        assert_eq!(
            activity[0].tool_call_id().map(ToolCallId::as_str),
            Some("call-terminal")
        );
    }
}

#[test]
fn action_call_id_is_only_attached_to_the_primary_and_not_supplemental_summaries() {
    let fixture = crate::test_support::TempDir::with_prefix("supplemental-call-id-summary-");
    let workspace = fixture.path().join("workspace");
    let toolchain = fixture.path().join("toolchain");
    let registry = fixture.path().join("registry");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(toolchain.join("bin")).unwrap();
    fs::create_dir_all(&registry).unwrap();
    fs::write(toolchain.join("bin/cargo"), b"\x7fELF").unwrap();
    fs::write(toolchain.join("bin/rustc"), b"\x7fELF").unwrap();

    let (mut session, task_id, turn_id) = running_turn(&workspace);
    session
        .authorize_offline_cargo_tests(
            task_id,
            OfflineCargoPolicy::new(&toolchain, &registry).expect("test policy"),
        )
        .expect("offline Cargo grant");
    let mut process_result = ProcessResult::empty(ProcessOutcome::Exited(0));
    process_result.tests_ran = true;
    process_result.executed_tests = Some(1);
    session.queue_offline_cargo_results_for_test(task_id, [process_result]);
    let mut decisions = MetadataDecisions::new([selection(
        WorkspaceAction::OfflineCargoTest { test_filter: None },
        "call-cargo",
    )]);

    let result = run_goal_turn_with_budget_and_extensions(
        &mut session,
        task_id,
        turn_id,
        "run the fixed offline test profile",
        1,
        &mut decisions,
        None,
    )
    .expect("bounded process turn");

    assert_eq!(
        result.stop_reason(),
        GoalTurnStopReason::ActionBudgetExhausted
    );
    let activity = session.get_task(task_id).unwrap().activity_history();
    assert_eq!(activity.len(), 3);
    assert!(matches!(
        activity[0].summary(),
        TurnActivitySummary::ProcessFinished {
            succeeded: true,
            ..
        }
    ));
    assert!(matches!(
        activity[1].summary(),
        TurnActivitySummary::OfflineCargoTestFinished { passed: true, .. }
    ));
    assert_eq!(
        activity[0].tool_call_id().map(ToolCallId::as_str),
        Some("call-cargo")
    );
    assert!(activity[1..]
        .iter()
        .all(|event| event.tool_call_id().is_none()));
}

#[test]
fn workspace_file_actions_report_observations_and_apply_the_requested_effect() {
    let workspace = crate::test_support::TempDir::with_prefix("workspace-action-roundtrip-");
    let (mut session, task_id, turn_id) = running_turn(workspace.path());
    let path = PathBuf::from("note.txt");
    let mut decisions = decisions([
        WorkspaceAction::CreateFile {
            path: path.clone(),
            contents: "first version\n".to_owned(),
        },
        WorkspaceAction::ReadFile { path: path.clone() },
        WorkspaceAction::Complete {
            result: "file read".to_owned(),
        },
    ]);

    let result = run_goal_turn_with_budget_and_extensions(
        &mut session,
        task_id,
        turn_id,
        "create and read a workspace file",
        3,
        &mut decisions,
        None,
    )
    .expect("bounded turn");

    assert_eq!(result.stop_reason(), GoalTurnStopReason::Completed);
    assert_eq!(
        result.observations(),
        &[
            WorkspaceObservation::FileCreated {
                path: path.clone(),
                bytes_written: "first version\n".len(),
            },
            WorkspaceObservation::FileRead {
                path,
                contents: "first version\n".to_owned(),
            },
        ]
    );
    assert_eq!(
        fs::read_to_string(workspace.path().join("note.txt")).unwrap(),
        "first version\n"
    );
    assert_eq!(
        result.outcome(),
        Some(&TurnOutcome::Success {
            result: "file read".to_owned(),
        })
    );
}

#[test]
fn workspace_directory_range_and_search_actions_report_their_results() {
    let workspace = crate::test_support::TempDir::with_prefix("workspace-action-searches-");
    fs::create_dir_all(workspace.path().join("src/nested")).unwrap();
    fs::write(
        workspace.path().join("src/alpha.txt"),
        "first line\nneedle here\nthird line\n",
    )
    .unwrap();
    fs::write(
        workspace.path().join("src/nested/deep.txt"),
        "deep needle\n",
    )
    .unwrap();
    let (mut session, task_id, turn_id) = running_turn(workspace.path());
    let source_path = PathBuf::from("src/alpha.txt");
    let source_directory = PathBuf::from("src");
    let generated_directory = PathBuf::from("generated");
    let mut decisions = decisions([
        WorkspaceAction::ReadRange {
            path: source_path.clone(),
            start_line: 2,
            max_lines: 2,
        },
        WorkspaceAction::ListDirectory {
            path: source_directory.clone(),
        },
        WorkspaceAction::CreateDirectory {
            path: generated_directory.clone(),
        },
        WorkspaceAction::SearchText {
            directory: source_directory.clone(),
            query: "needle".to_owned(),
        },
        WorkspaceAction::SearchTreeText {
            directory: source_directory.clone(),
            query: "needle".to_owned(),
        },
        WorkspaceAction::Complete {
            result: "workspace inspected".to_owned(),
        },
    ]);

    let result = run_goal_turn_with_budget_and_extensions(
        &mut session,
        task_id,
        turn_id,
        "inspect workspace files",
        6,
        &mut decisions,
        None,
    )
    .expect("bounded turn");

    assert_eq!(result.stop_reason(), GoalTurnStopReason::Completed);
    assert_eq!(
        result.observations(),
        &[
            WorkspaceObservation::FileRangeRead {
                path: source_path,
                start_line: 2,
                end_line: 3,
                excerpt: "needle here\nthird line".to_owned(),
            },
            WorkspaceObservation::DirectoryListed {
                path: source_directory.clone(),
                entries: vec![OsString::from("alpha.txt"), OsString::from("nested")],
            },
            WorkspaceObservation::DirectoryCreated {
                path: generated_directory.clone(),
            },
            WorkspaceObservation::TextSearched {
                directory: source_directory.clone(),
                locations: vec![WorkspaceSearchLocation {
                    path: PathBuf::from("src/alpha.txt"),
                    line: 2,
                }],
            },
            WorkspaceObservation::TreeTextSearched {
                directory: source_directory,
                locations: vec![
                    WorkspaceSearchLocation {
                        path: PathBuf::from("src/alpha.txt"),
                        line: 2,
                    },
                    WorkspaceSearchLocation {
                        path: PathBuf::from("src/nested/deep.txt"),
                        line: 1,
                    },
                ],
            },
        ]
    );
    assert!(workspace.path().join("generated").is_dir());
}

#[test]
fn missing_workspace_file_keeps_its_typed_failure_observation() {
    let workspace = crate::test_support::TempDir::with_prefix("workspace-action-missing-read-");
    let (mut session, task_id, turn_id) = running_turn(workspace.path());
    let path = PathBuf::from("missing.txt");
    let mut decisions = decisions([WorkspaceAction::ReadFile { path: path.clone() }]);

    let result = run_goal_turn_with_budget_and_extensions(
        &mut session,
        task_id,
        turn_id,
        "read a missing workspace file",
        1,
        &mut decisions,
        None,
    )
    .expect("workspace read failure is an observed turn result");

    assert_eq!(result.stop_reason(), GoalTurnStopReason::ActionFailed);
    assert!(matches!(
        result.observations(),
        [WorkspaceObservation::ActionFailed {
            action: WorkspaceAction::ReadFile { path: failed_path },
            error: GoalTurnError::WorkspaceRead(WorkspaceReadError::File { .. }),
        }] if failed_path == &path
    ));
    assert!(matches!(
        result.outcome(),
        Some(TurnOutcome::Failure { .. })
    ));
}

#[test]
fn stale_expected_revision_prevents_workspace_text_replacement() {
    let workspace = crate::test_support::TempDir::with_prefix("workspace-action-stale-replace-");
    fs::write(workspace.path().join("note.txt"), "first version\n").unwrap();
    let (mut session, task_id, turn_id) = running_turn(workspace.path());
    let path = PathBuf::from("note.txt");
    let mut decisions = decisions([WorkspaceAction::ReplaceText {
        path: path.clone(),
        match_text: "first".to_owned(),
        replacement_text: "second".to_owned(),
    }]);
    decisions.expected_revision = Some("stale-revision".to_owned());

    let result = run_goal_turn_with_budget_and_extensions(
        &mut session,
        task_id,
        turn_id,
        "replace text using an old file revision",
        1,
        &mut decisions,
        None,
    )
    .expect("stale replacement is reported as an action failure");

    assert_eq!(result.stop_reason(), GoalTurnStopReason::ActionFailed);
    assert!(matches!(
        result.observations(),
        [WorkspaceObservation::TextReplacementFailed {
            path: failed_path,
            error: GoalTurnError::WorkspaceReplace(WorkspaceReplaceError::File { .. }),
        }] if failed_path == &path
    ));
    assert_eq!(
        fs::read_to_string(workspace.path().join("note.txt")).unwrap(),
        "first version\n"
    );
}

#[test]
fn stale_expected_revision_prevents_workspace_patch_application() {
    let workspace = crate::test_support::TempDir::with_prefix("workspace-action-stale-patch-");
    fs::write(workspace.path().join("note.txt"), "first version\n").unwrap();
    let (mut session, task_id, turn_id) = running_turn(workspace.path());
    let path = PathBuf::from("note.txt");
    let mut decisions = decisions([WorkspaceAction::ApplyPatch {
        path: path.clone(),
        patch: "--- a/note.txt\n+++ b/note.txt\n@@ -1 +1 @@\n-first version\n+second version\n"
            .to_owned(),
    }]);
    decisions.expected_revision = Some("stale-revision".to_owned());

    let result = run_goal_turn_with_budget_and_extensions(
        &mut session,
        task_id,
        turn_id,
        "apply a patch using an old file revision",
        1,
        &mut decisions,
        None,
    )
    .expect("stale patch is reported as an action failure");

    assert_eq!(result.stop_reason(), GoalTurnStopReason::ActionFailed);
    assert!(matches!(
        result.observations(),
        [WorkspaceObservation::PatchFailed {
            path: failed_path,
            error: GoalTurnError::WorkspaceReplace(WorkspaceReplaceError::File { .. }),
        }] if failed_path == &path
    ));
    assert_eq!(
        fs::read_to_string(workspace.path().join("note.txt")).unwrap(),
        "first version\n"
    );
}
