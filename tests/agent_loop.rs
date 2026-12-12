use rejentt::agent_loop::{
    run_goal_turn, run_goal_turn_with_budget, BoundedDecisionSource, DecisionFailureCode,
    GoalTurnError, GoalTurnStopReason, WorkspaceAction, WorkspaceObservation,
};
use rejentt::task_lifecycle::{
    TaskHistoryTransition, TaskSession, TaskState, TurnActivityAction, TurnActivitySummary,
    TurnOutcome, TurnState, WorkspaceReadError, WorkspaceSearchLocation, WorkspaceWriteError,
};
#[path = "../src/test_support.rs"]
mod test_support;
use std::cell::Cell;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use test_support::{with_current_dir, TempDir};
use uuid::Uuid;

const MAX_FILE_SIZE: usize = 1024 * 1024;

fn running_turn(session: &mut TaskSession, goal: &str) -> (Uuid, Uuid) {
    let task = session.create_task(goal);
    task.transition(TaskState::Running).unwrap();
    let task_id = task.id();
    let turn_id = task.create_turn().unwrap();
    task.transition_turn(turn_id, TurnState::Running).unwrap();
    (task_id, turn_id)
}

#[test]
fn legacy_decision_sources_return_no_tool_call_id_and_cancellation_does_not_dispatch() {
    let calls = Cell::new(0);
    let mut source = |_: &str, _: &[WorkspaceObservation]| {
        calls.set(calls.get() + 1);
        WorkspaceAction::Continue
    };

    let selected = source.choose_action_with_metadata("goal", &[], None, None);

    assert_eq!(selected.action, WorkspaceAction::Continue);
    assert!(selected.tool_call_id.is_none());
    assert_eq!(calls.get(), 1);

    let cancellation = AtomicBool::new(true);
    let selected = source.choose_action_with_metadata("goal", &[], None, Some(&cancellation));

    assert_eq!(selected.action, WorkspaceAction::Cancel);
    assert!(selected.tool_call_id.is_none());
    assert_eq!(calls.get(), 1);
    assert!(cancellation.load(Ordering::SeqCst));
}

fn run_single_action(
    workspace: &Path,
    action: WorkspaceAction,
) -> (
    Result<rejentt::agent_loop::GoalTurnResult, GoalTurnError>,
    TaskSession,
    Uuid,
    Uuid,
) {
    let mut session = TaskSession::new();
    let (task_id, turn_id) = with_current_dir(workspace, || {
        running_turn(&mut session, "Test a workspace action")
    });
    let mut decisions = move |_: &str| action.clone();
    let result = with_current_dir(workspace, || {
        run_goal_turn(
            &mut session,
            task_id,
            turn_id,
            "Test a workspace action",
            &mut decisions,
        )
    });
    (result, session, task_id, turn_id)
}

#[test]
fn goal_turn_reads_one_file_and_records_the_matching_outcome() {
    let workspace = TempDir::new();
    fs::write(workspace.path().join("note.txt"), "bounded task context").unwrap();
    let goal = "Read the task context";
    let mut session = TaskSession::new();
    let (task_id, turn_id) =
        with_current_dir(workspace.path(), || running_turn(&mut session, goal));
    let mut received_goal = None;
    let mut decisions_called = 0;
    let mut decisions = |selected_goal: &str| {
        decisions_called += 1;
        received_goal = Some(selected_goal.to_owned());
        WorkspaceAction::ReadFile {
            path: PathBuf::from("note.txt"),
        }
    };

    let result = run_goal_turn(&mut session, task_id, turn_id, goal, &mut decisions).unwrap();

    assert_eq!(received_goal.as_deref(), Some(goal));
    assert_eq!(decisions_called, 1);
    assert_eq!(result.task_id(), task_id);
    assert_eq!(result.turn_id(), turn_id);
    assert_eq!(result.read_result(), "bounded task context");
    let expected_outcome = TurnOutcome::Success {
        result: "bounded task context".to_owned(),
    };
    assert_eq!(result.outcome(), Some(&expected_outcome));
    let task = session.get_task(task_id).unwrap();
    let turn = task.get_turn(turn_id).unwrap();
    assert_eq!(turn.state(), TurnState::Succeeded);
    assert_eq!(turn.outcome(), Some(&expected_outcome));
    assert_eq!(
        turn.activity_history(),
        [TurnActivitySummary::FileRead { bytes_read: 20 }]
    );
    assert_eq!(
        task.activity_history()[0].summary(),
        TurnActivitySummary::FileRead { bytes_read: 20 }
    );
    assert_eq!(
        task.history().last().unwrap().transition(),
        TaskHistoryTransition::Turn {
            turn_id,
            previous_state: TurnState::Running,
            new_state: TurnState::Succeeded,
        }
    );
}

#[test]
fn goal_turn_reads_a_bounded_range_and_retains_only_range_metadata() {
    let workspace = TempDir::new();
    fs::write(workspace.path().join("note.txt"), "first\nβeta\nlast").unwrap();
    let excerpt = "βeta\nlast";
    let action = WorkspaceAction::ReadRange {
        path: PathBuf::from("note.txt"),
        start_line: 2,
        max_lines: 2,
    };

    let (result, session, task_id, turn_id) = run_single_action(workspace.path(), action);
    let result = result.unwrap();

    assert_eq!(result.actions_taken(), 1);
    assert_eq!(result.read_result(), excerpt);
    assert_eq!(
        result.observations(),
        [WorkspaceObservation::FileRangeRead {
            path: PathBuf::from("note.txt"),
            start_line: 2,
            end_line: 3,
            excerpt: excerpt.to_owned(),
        }]
    );
    assert_eq!(
        result.outcome(),
        Some(&TurnOutcome::Success {
            result: excerpt.to_owned(),
        })
    );

    let task = session.get_task(task_id).unwrap();
    let turn = task.get_turn(turn_id).unwrap();
    let summary = TurnActivitySummary::FileRangeRead {
        start_line: 2,
        end_line: 3,
        bytes_returned: excerpt.len(),
    };
    assert_eq!(turn.activity_history(), [summary]);
    assert_eq!(task.activity_history()[0].summary(), summary);
    assert!(!format!("{:?}", turn.activity_history()).contains("βeta"));
    assert!(!format!("{:?}", task.activity_history()).contains("last"));
    assert!(!format!("{:?}", task.history()).contains("βeta"));
}

#[test]
fn goal_turn_range_reads_define_empty_and_newline_boundary_lines() {
    let workspace = TempDir::new();
    let cases = [
        ("empty.txt", "", 1, 1, None),
        ("newline.txt", "\n", 1, 1, Some((1, 1, ""))),
        (
            "trailing-newline.txt",
            "first\nsecond\n",
            2,
            2,
            Some((2, 2, "second")),
        ),
        (
            "no-trailing-newline.txt",
            "first\nsecond",
            2,
            2,
            Some((2, 2, "second")),
        ),
    ];

    for (path, contents, start_line, max_lines, expected) in cases {
        fs::write(workspace.path().join(path), contents).unwrap();
        let action = WorkspaceAction::ReadRange {
            path: PathBuf::from(path),
            start_line,
            max_lines,
        };
        let (result, session, task_id, turn_id) = run_single_action(workspace.path(), action);
        match expected {
            Some((expected_start, expected_end, expected_excerpt)) => {
                let result = result.unwrap();
                let [WorkspaceObservation::FileRangeRead {
                    start_line,
                    end_line,
                    excerpt,
                    ..
                }] = result.observations()
                else {
                    panic!("successful range read must return one excerpt observation");
                };
                assert_eq!(
                    (*start_line, *end_line, excerpt.as_str()),
                    (expected_start, expected_end, expected_excerpt)
                );
            }
            None => {
                let error = result.unwrap_err();
                assert!(error.to_string().contains("starting line 1 does not exist"));
                let turn = session
                    .get_task(task_id)
                    .unwrap()
                    .get_turn(turn_id)
                    .unwrap();
                assert_eq!(turn.state(), TurnState::Failed);
                assert_eq!(
                    turn.activity_history(),
                    [TurnActivitySummary::ActionFailed {
                        action: TurnActivityAction::ReadRange,
                    }]
                );
            }
        }
    }
}

#[test]
fn failed_range_action_counts_once_and_stops_later_decisions() {
    let workspace = TempDir::new();
    fs::write(workspace.path().join("note.txt"), "private excerpt").unwrap();
    let mut session = TaskSession::new();
    let (task_id, turn_id) = with_current_dir(workspace.path(), || {
        running_turn(&mut session, "Stop on a bad range")
    });
    let mut decisions_called = 0;
    let mut decisions = |_: &str, _: &[WorkspaceObservation]| {
        decisions_called += 1;
        if decisions_called == 1 {
            WorkspaceAction::ReadRange {
                path: PathBuf::from("note.txt"),
                start_line: 0,
                max_lines: 2,
            }
        } else {
            WorkspaceAction::Complete {
                result: "must not run".to_owned(),
            }
        }
    };

    let result = with_current_dir(workspace.path(), || {
        run_goal_turn_with_budget(
            &mut session,
            task_id,
            turn_id,
            "Stop on a bad range",
            4,
            &mut decisions,
        )
        .unwrap()
    });

    assert_eq!(decisions_called, 1);
    assert_eq!(result.actions_taken(), 1);
    assert_eq!(result.stop_reason(), GoalTurnStopReason::ActionFailed);
    let [WorkspaceObservation::ActionFailed { action, error }] = result.observations() else {
        panic!("a rejected range must produce one failed observation");
    };
    assert!(matches!(action, WorkspaceAction::ReadRange { .. }));
    assert!(error.to_string().contains("starting line must be positive"));
    assert_eq!(
        result.outcome(),
        Some(&TurnOutcome::Failure {
            detail: error.to_string(),
        })
    );
    let task = session.get_task(task_id).unwrap();
    let turn = task.get_turn(turn_id).unwrap();
    let failed = [TurnActivitySummary::ActionFailed {
        action: TurnActivityAction::ReadRange,
    }];
    assert_eq!(turn.activity_history(), failed);
    assert_eq!(task.activity_history()[0].summary(), failed[0]);
    assert!(!format!("{:?}", task.history()).contains("private excerpt"));
}

#[test]
fn range_read_enforces_line_and_excerpt_limits_without_partial_content() {
    let workspace = TempDir::new();
    let two_hundred_lines = format!("{}line", "line\n".repeat(199));
    fs::write(workspace.path().join("lines.txt"), &two_hundred_lines).unwrap();
    fs::write(
        workspace.path().join("exact-limit.txt"),
        "x".repeat(64 * 1024),
    )
    .unwrap();
    fs::write(
        workspace.path().join("over-limit.txt"),
        "x".repeat(64 * 1024 + 1),
    )
    .unwrap();

    let accepted = WorkspaceAction::ReadRange {
        path: PathBuf::from("lines.txt"),
        start_line: 1,
        max_lines: 200,
    };
    let (result, _, _, _) = run_single_action(workspace.path(), accepted);
    let result = result.unwrap();
    let [WorkspaceObservation::FileRangeRead {
        start_line,
        end_line,
        excerpt,
        ..
    }] = result.observations()
    else {
        panic!("200 available lines must be readable");
    };
    assert_eq!((*start_line, *end_line), (1, 200));
    assert_eq!(excerpt.lines().count(), 200);

    let exact_limit = WorkspaceAction::ReadRange {
        path: PathBuf::from("exact-limit.txt"),
        start_line: 1,
        max_lines: 1,
    };
    let (result, _, _, _) = run_single_action(workspace.path(), exact_limit);
    assert_eq!(result.unwrap().read_result().len(), 64 * 1024);

    for (path, start_line, max_lines, expected_error) in [
        (
            "lines.txt",
            1,
            201,
            "requested line count exceeds 200 lines",
        ),
        ("lines.txt", 1, 0, "line count must be positive"),
        ("over-limit.txt", 1, 1, "selected excerpt exceeds 64 KiB"),
        ("lines.txt", 201, 1, "starting line 201 does not exist"),
    ] {
        let action = WorkspaceAction::ReadRange {
            path: PathBuf::from(path),
            start_line,
            max_lines,
        };
        let (result, session, task_id, turn_id) = run_single_action(workspace.path(), action);
        let error = result.unwrap_err();
        assert!(error.to_string().contains(expected_error), "{error}");
        let task = session.get_task(task_id).unwrap();
        let turn = task.get_turn(turn_id).unwrap();
        assert_eq!(
            turn.activity_history(),
            [TurnActivitySummary::ActionFailed {
                action: TurnActivityAction::ReadRange,
            }]
        );
        assert!(!format!("{:?}", task.activity_history()).contains('x'));
    }
}

#[test]
fn range_read_uses_existing_path_utf8_file_type_and_size_safety() {
    let parent = TempDir::new();
    let workspace = parent.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    fs::write(parent.path().join("outside.txt"), "outside").unwrap();
    fs::write(workspace.join("invalid.txt"), [0xff]).unwrap();
    fs::create_dir(workspace.join("folder")).unwrap();
    fs::write(workspace.join("large.txt"), vec![b'x'; MAX_FILE_SIZE + 1]).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        symlink(
            parent.path().join("outside.txt"),
            workspace.join("escape.txt"),
        )
        .unwrap();
    }

    for (path, expected_error) in [
        (
            "../outside.txt",
            "path must stay inside the current directory",
        ),
        ("invalid.txt", "not valid UTF-8"),
        ("folder", "not a regular file"),
        ("large.txt", "file exceeds 1 MiB"),
    ] {
        let action = WorkspaceAction::ReadRange {
            path: PathBuf::from(path),
            start_line: 1,
            max_lines: 1,
        };
        let (result, _, _, _) = run_single_action(&workspace, action);
        let error = result.unwrap_err();
        assert!(error.to_string().contains(expected_error), "{error}");
    }

    #[cfg(unix)]
    {
        let action = WorkspaceAction::ReadRange {
            path: PathBuf::from("escape.txt"),
            start_line: 1,
            max_lines: 1,
        };
        let (result, _, _, _) = run_single_action(&workspace, action);
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("path must stay inside the current directory"));
    }
}

#[test]
fn rejected_workspace_read_fails_the_turn_with_a_matching_outcome() {
    let root = TempDir::new();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let outside_file = root.path().join("outside.txt");
    fs::write(&outside_file, "stay outside").unwrap();
    let mut session = TaskSession::new();
    let (task_id, turn_id) =
        with_current_dir(&workspace, || running_turn(&mut session, "Read a file"));
    let mut decisions = |_goal: &str| WorkspaceAction::ReadFile {
        path: PathBuf::from("../outside.txt"),
    };

    let error = run_goal_turn(
        &mut session,
        task_id,
        turn_id,
        "Read a file",
        &mut decisions,
    )
    .unwrap_err();

    assert!(error
        .to_string()
        .contains("path must stay inside the current directory"));
    let turn = session
        .get_task(task_id)
        .unwrap()
        .get_turn(turn_id)
        .unwrap();
    assert_eq!(turn.state(), TurnState::Failed);
    let outcome = TurnOutcome::Failure {
        detail: error.to_string(),
    };
    assert_eq!(turn.outcome(), Some(&outcome));
    assert_eq!(
        session
            .get_task(task_id)
            .unwrap()
            .history()
            .last()
            .unwrap()
            .transition(),
        TaskHistoryTransition::Turn {
            turn_id,
            previous_state: TurnState::Running,
            new_state: TurnState::Failed,
        }
    );
    assert_eq!(fs::read_to_string(outside_file).unwrap(), "stay outside");
}

#[test]
fn over_limit_directory_listing_fails_once_without_retaining_names_or_deciding_again() {
    let workspace = TempDir::new();
    for index in 0..1025 {
        fs::write(workspace.path().join(format!("entry-{index:04}")), "").unwrap();
    }
    let mut session = TaskSession::new();
    let (task_id, turn_id) = with_current_dir(workspace.path(), || {
        running_turn(&mut session, "List the workspace")
    });
    let mut decisions_called = 0;
    let mut decisions = |_: &str, _: &[WorkspaceObservation]| {
        decisions_called += 1;
        if decisions_called == 1 {
            WorkspaceAction::ListDirectory {
                path: PathBuf::from("."),
            }
        } else {
            WorkspaceAction::Complete {
                result: "should not run".to_owned(),
            }
        }
    };

    let result = run_goal_turn_with_budget(
        &mut session,
        task_id,
        turn_id,
        "List the workspace",
        3,
        &mut decisions,
    )
    .unwrap();

    assert_eq!(decisions_called, 1);
    assert_eq!(result.actions_taken(), 1);
    assert_eq!(result.stop_reason(), GoalTurnStopReason::ActionFailed);
    let [WorkspaceObservation::ActionFailed { action, error }] = result.observations() else {
        panic!("over-limit listing must produce one failed observation");
    };
    assert!(matches!(action, WorkspaceAction::ListDirectory { .. }));
    let failure = error.to_string();
    assert!(
        failure.contains("directory exceeds 1,024 entries"),
        "{failure}"
    );
    let expected_outcome = TurnOutcome::Failure {
        detail: failure.clone(),
    };
    assert_eq!(result.outcome(), Some(&expected_outcome));
    assert!(!format!("{:?}", result.observations()).contains("entry-"));

    let task = session.get_task(task_id).unwrap();
    let turn = task.get_turn(turn_id).unwrap();
    assert_eq!(turn.state(), TurnState::Failed);
    assert_eq!(turn.outcome(), Some(&expected_outcome));
    let failed_activity = [TurnActivitySummary::ActionFailed {
        action: TurnActivityAction::ListDirectory,
    }];
    assert_eq!(turn.activity_history(), failed_activity);
    assert_eq!(task.activity_history()[0].summary(), failed_activity[0]);
    assert!(!format!("{:?}", task.history()).contains("entry-"));
    assert!(!format!("{:?}", task.activity_history()).contains("entry-"));
    assert_eq!(
        task.history().last().unwrap().transition(),
        TaskHistoryTransition::Turn {
            turn_id,
            previous_state: TurnState::Running,
            new_state: TurnState::Failed,
        }
    );
}

#[test]
fn foreign_turn_errors_leave_both_tasks_and_histories_unchanged() {
    let workspace = TempDir::new();
    let mut session = TaskSession::new();
    let (task_id, _) = with_current_dir(workspace.path(), || {
        running_turn(&mut session, "First task")
    });
    let (second_task_id, foreign_turn_id) = with_current_dir(workspace.path(), || {
        running_turn(&mut session, "Second task")
    });
    let first_history = session.get_task(task_id).unwrap().history().to_vec();
    let second_history = session.get_task(second_task_id).unwrap().history().to_vec();
    let decision_calls = std::cell::Cell::new(0);
    let mut decisions = |_goal: &str| {
        decision_calls.set(decision_calls.get() + 1);
        WorkspaceAction::ReadFile {
            path: PathBuf::from("note.txt"),
        }
    };

    let error = run_goal_turn(
        &mut session,
        task_id,
        foreign_turn_id,
        "Read a file",
        &mut decisions,
    )
    .unwrap_err();

    assert!(matches!(
        error,
        rejentt::agent_loop::GoalTurnError::WorkspaceRead(WorkspaceReadError::ForeignTurn { .. })
    ));
    assert_eq!(decision_calls.get(), 0);
    assert_eq!(session.get_task(task_id).unwrap().history(), first_history);
    assert_eq!(
        session.get_task(second_task_id).unwrap().history(),
        second_history
    );
    assert_eq!(
        session
            .get_task(second_task_id)
            .unwrap()
            .get_turn(foreign_turn_id)
            .unwrap()
            .state(),
        TurnState::Running
    );
    assert_eq!(
        session
            .get_task(second_task_id)
            .unwrap()
            .get_turn(foreign_turn_id)
            .unwrap()
            .outcome(),
        None
    );
}

#[test]
fn nonrunning_turn_errors_leave_its_state_and_history_unchanged() {
    let workspace = TempDir::new();
    let mut session = TaskSession::new();
    let (task_id, turn_id) = with_current_dir(workspace.path(), || {
        let task = session.create_task("Pending task");
        let task_id = task.id();
        let turn_id = task.create_turn().unwrap();
        (task_id, turn_id)
    });
    let history = session.get_task(task_id).unwrap().history().to_vec();
    let mut decisions = |_goal: &str| WorkspaceAction::ReadFile {
        path: PathBuf::from("note.txt"),
    };

    let error = run_goal_turn(
        &mut session,
        task_id,
        turn_id,
        "Read a file",
        &mut decisions,
    )
    .unwrap_err();

    assert!(matches!(
        error,
        rejentt::agent_loop::GoalTurnError::WorkspaceRead(
            WorkspaceReadError::TurnNotRunning {
                turn_id: actual_turn_id,
                state: TurnState::Pending,
            }
        ) if actual_turn_id == turn_id
    ));
    let task = session.get_task(task_id).unwrap();
    assert_eq!(task.history(), history);
    assert_eq!(task.get_turn(turn_id).unwrap().state(), TurnState::Pending);
    assert_eq!(task.get_turn(turn_id).unwrap().outcome(), None);
}

#[test]
fn unsupported_action_fails_the_turn_without_running_a_workspace_operation() {
    let workspace = TempDir::new();
    let mut session = TaskSession::new();
    let (task_id, turn_id) = with_current_dir(workspace.path(), || {
        running_turn(&mut session, "Create a file")
    });
    let mut received_goal = None;
    let mut decisions = |goal: &str| {
        received_goal = Some(goal.to_owned());
        WorkspaceAction::Unsupported {
            action: "write_file".to_owned(),
        }
    };

    let error = run_goal_turn(
        &mut session,
        task_id,
        turn_id,
        "Create a file",
        &mut decisions,
    )
    .unwrap_err();

    assert_eq!(received_goal.as_deref(), Some("Create a file"));
    assert!(matches!(
        error,
        rejentt::agent_loop::GoalTurnError::UnsupportedAction { ref action }
            if action == "write_file"
    ));
    let turn = session
        .get_task(task_id)
        .unwrap()
        .get_turn(turn_id)
        .unwrap();
    assert_eq!(turn.state(), TurnState::Failed);
    assert_eq!(
        turn.outcome(),
        Some(&TurnOutcome::Failure {
            detail: error.to_string(),
        })
    );
    assert_eq!(
        session
            .get_task(task_id)
            .unwrap()
            .history()
            .last()
            .unwrap()
            .transition(),
        TaskHistoryTransition::Turn {
            turn_id,
            previous_state: TurnState::Running,
            new_state: TurnState::Failed,
        }
    );
    assert!(fs::read_dir(workspace.path()).unwrap().next().is_none());
}

#[test]
fn classified_decision_failure_is_reported_separately_from_unsupported_action() {
    let workspace = TempDir::new();
    let mut session = TaskSession::new();
    let (task_id, turn_id) = with_current_dir(workspace.path(), || {
        running_turn(&mut session, "Read a file")
    });
    let action = WorkspaceAction::Unsupported {
        action: "decision_failure:provider_unavailable".to_owned(),
    };
    assert_eq!(
        action.decision_failure_code(),
        Some(DecisionFailureCode::ProviderUnavailable)
    );
    let mut decisions = |_: &str| action.clone();

    let error = run_goal_turn(
        &mut session,
        task_id,
        turn_id,
        "Read a file",
        &mut decisions,
    )
    .unwrap_err();

    assert!(matches!(
        error,
        GoalTurnError::UnsupportedAction { ref action }
            if action == "decision_failure:provider_unavailable"
    ));
    assert_eq!(
        error.decision_failure_code(),
        Some(DecisionFailureCode::ProviderUnavailable)
    );
    assert_eq!(
        error.to_string(),
        "model decision failed: provider_unavailable"
    );
    let turn = session
        .get_task(task_id)
        .unwrap()
        .get_turn(turn_id)
        .unwrap();
    assert_eq!(
        turn.outcome(),
        Some(&TurnOutcome::Failure {
            detail: "model decision failed: provider_unavailable".to_owned(),
        })
    );
    assert!(fs::read_dir(workspace.path()).unwrap().next().is_none());
}

#[test]
fn bounded_goal_turn_passes_goal_and_ordered_observations_to_each_decision() {
    let workspace = TempDir::new();
    fs::write(workspace.path().join("first.txt"), "first observation").unwrap();
    fs::create_dir(workspace.path().join("docs")).unwrap();
    fs::write(workspace.path().join("docs/guide.txt"), "guide").unwrap();
    let goal = "Inspect the workspace in steps";
    let mut session = TaskSession::new();
    let (task_id, turn_id) =
        with_current_dir(workspace.path(), || running_turn(&mut session, goal));
    let mut decision_inputs = Vec::new();
    let mut decisions = |received_goal: &str, observations: &[WorkspaceObservation]| {
        decision_inputs.push((received_goal.to_owned(), observations.to_vec()));
        match observations.len() {
            0 => WorkspaceAction::ReadFile {
                path: PathBuf::from("first.txt"),
            },
            1 => WorkspaceAction::ListDirectory {
                path: PathBuf::from("docs"),
            },
            _ => WorkspaceAction::Complete {
                result: "workspace inspected".to_owned(),
            },
        }
    };

    let result =
        run_goal_turn_with_budget(&mut session, task_id, turn_id, goal, 3, &mut decisions).unwrap();

    assert_eq!(decision_inputs.len(), 3);
    assert!(decision_inputs
        .iter()
        .all(|(seen_goal, _)| seen_goal == goal));
    assert!(decision_inputs[0].1.is_empty());
    assert_eq!(decision_inputs[1].1, result.observations()[..1]);
    assert_eq!(decision_inputs[2].1, result.observations());
    assert_eq!(result.actions_taken(), 3);
    assert_eq!(result.stop_reason(), GoalTurnStopReason::Completed);
    assert_eq!(
        result.observations(),
        &[
            WorkspaceObservation::FileRead {
                path: PathBuf::from("first.txt"),
                contents: "first observation".to_owned(),
            },
            WorkspaceObservation::DirectoryListed {
                path: PathBuf::from("docs"),
                entries: vec![std::ffi::OsString::from("guide.txt")],
            },
        ]
    );
    let expected_outcome = TurnOutcome::Success {
        result: "workspace inspected".to_owned(),
    };
    assert_eq!(result.outcome(), Some(&expected_outcome));
    let task = session.get_task(task_id).unwrap();
    let turn = task.get_turn(turn_id).unwrap();
    assert_eq!(turn.state(), TurnState::Succeeded);
    assert_eq!(turn.outcome(), Some(&expected_outcome));
    let expected_activity = [
        TurnActivitySummary::FileRead { bytes_read: 17 },
        TurnActivitySummary::DirectoryListed { entry_count: 1 },
        TurnActivitySummary::Completed,
    ];
    assert_eq!(turn.activity_history(), expected_activity);
    assert_eq!(
        task.activity_history()
            .iter()
            .map(|event| (event.turn_id(), event.summary()))
            .collect::<Vec<_>>(),
        expected_activity.map(|summary| (turn_id, summary))
    );
    assert_eq!(
        task.activity_history()
            .iter()
            .map(|event| event.sequence())
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert!(matches!(
        task.history().last().unwrap().transition(),
        TaskHistoryTransition::Turn {
            turn_id: recorded_turn_id,
            previous_state: TurnState::Running,
            new_state: TurnState::Succeeded,
        } if recorded_turn_id == turn_id
    ));
}

#[test]
fn bounded_goal_turn_creates_a_file_with_metadata_and_ordered_observations() {
    let workspace = TempDir::new();
    fs::write(workspace.path().join("first.txt"), "first").unwrap();
    let contents = "created café 🔒";
    let bytes_written = contents.len();
    let goal = "Read a note, create a file, and finish";
    let mut session = TaskSession::new();
    let (task_id, turn_id) =
        with_current_dir(workspace.path(), || running_turn(&mut session, goal));
    let mut decision_inputs = Vec::new();
    let mut decisions = |received_goal: &str, observations: &[WorkspaceObservation]| {
        decision_inputs.push((received_goal.to_owned(), observations.to_vec()));
        match observations.len() {
            0 => WorkspaceAction::ReadFile {
                path: PathBuf::from("first.txt"),
            },
            1 => WorkspaceAction::CreateFile {
                path: PathBuf::from("created.txt"),
                contents: contents.to_owned(),
            },
            _ => WorkspaceAction::Complete {
                result: "file created".to_owned(),
            },
        }
    };

    let result =
        run_goal_turn_with_budget(&mut session, task_id, turn_id, goal, 3, &mut decisions).unwrap();

    assert_eq!(decision_inputs.len(), 3);
    assert!(decision_inputs
        .iter()
        .all(|(received_goal, _)| received_goal == goal));
    assert!(decision_inputs[0].1.is_empty());
    assert_eq!(decision_inputs[1].1, result.observations()[..1]);
    assert_eq!(decision_inputs[2].1, result.observations());
    assert_eq!(result.actions_taken(), 3);
    assert_eq!(result.stop_reason(), GoalTurnStopReason::Completed);
    assert_eq!(
        result.observations(),
        &[
            WorkspaceObservation::FileRead {
                path: PathBuf::from("first.txt"),
                contents: "first".to_owned(),
            },
            WorkspaceObservation::FileCreated {
                path: PathBuf::from("created.txt"),
                bytes_written,
            },
        ]
    );
    assert_eq!(result.read_result(), "first");
    assert_eq!(
        fs::read_to_string(workspace.path().join("created.txt")).unwrap(),
        contents
    );

    let task = session.get_task(task_id).unwrap();
    let turn = task.get_turn(turn_id).unwrap();
    assert_eq!(turn.state(), TurnState::Succeeded);
    assert_eq!(turn.outcome(), result.outcome());
    assert_eq!(
        turn.activity_history(),
        [
            TurnActivitySummary::FileRead { bytes_read: 5 },
            TurnActivitySummary::FileCreated { bytes_written },
            TurnActivitySummary::Completed,
        ]
    );
    assert!(!format!("{:?}", turn.activity_history()).contains(contents));
    assert_eq!(
        task.activity_history()
            .iter()
            .map(|event| event.summary())
            .collect::<Vec<_>>(),
        turn.activity_history()
    );
    assert_eq!(
        task.history().last().unwrap().transition(),
        TaskHistoryTransition::Turn {
            turn_id,
            previous_state: TurnState::Running,
            new_state: TurnState::Succeeded,
        }
    );
}

#[test]
fn bounded_goal_turn_creates_directory_then_uses_existing_file_action() {
    let workspace = TempDir::new();
    let directory = PathBuf::from("private directory");
    let contents = "private caller payload";
    let goal = "Create a workspace directory and file";
    let mut session = TaskSession::new();
    let (task_id, turn_id) =
        with_current_dir(workspace.path(), || running_turn(&mut session, goal));
    let mut decisions = [
        WorkspaceAction::CreateDirectory {
            path: directory.clone(),
        },
        WorkspaceAction::CreateFile {
            path: directory.join("note.txt"),
            contents: contents.to_owned(),
        },
        WorkspaceAction::Complete {
            result: "finished".to_owned(),
        },
    ]
    .into_iter();
    let mut decision_count = 0;
    let mut source = |_: &str, _: &[WorkspaceObservation]| {
        decision_count += 1;
        decisions.next().unwrap()
    };

    let result =
        run_goal_turn_with_budget(&mut session, task_id, turn_id, goal, 3, &mut source).unwrap();

    assert_eq!(decision_count, 3);
    assert_eq!(result.actions_taken(), 3);
    assert_eq!(result.stop_reason(), GoalTurnStopReason::Completed);
    assert_eq!(
        result.observations(),
        [
            WorkspaceObservation::DirectoryCreated {
                path: directory.clone(),
            },
            WorkspaceObservation::FileCreated {
                path: directory.join("note.txt"),
                bytes_written: contents.len(),
            },
        ]
    );
    assert_eq!(
        fs::read_to_string(workspace.path().join(&directory).join("note.txt")).unwrap(),
        contents
    );

    let task = session.get_task(task_id).unwrap();
    let turn = task.get_turn(turn_id).unwrap();
    assert_eq!(turn.state(), TurnState::Succeeded);
    assert_eq!(turn.outcome(), result.outcome());
    assert_eq!(
        turn.activity_history(),
        [
            TurnActivitySummary::DirectoryCreated,
            TurnActivitySummary::FileCreated {
                bytes_written: contents.len(),
            },
            TurnActivitySummary::Completed,
        ]
    );
    let retained = format!("{:?} {:?}", task.activity_history(), task.history());
    assert!(!retained.contains("private directory"));
    assert!(!retained.contains(contents));
}

#[test]
fn failed_directory_action_records_one_failure_and_stops_deciding() {
    let workspace = TempDir::new();
    let goal = "Reject a directory escape";
    let mut session = TaskSession::new();
    let (task_id, turn_id) =
        with_current_dir(workspace.path(), || running_turn(&mut session, goal));
    let mut decision_count = 0;
    let mut source = |_: &str, _: &[WorkspaceObservation]| {
        decision_count += 1;
        WorkspaceAction::CreateDirectory {
            path: PathBuf::from("../must-not-exist"),
        }
    };

    let result =
        run_goal_turn_with_budget(&mut session, task_id, turn_id, goal, 2, &mut source).unwrap();

    assert_eq!(decision_count, 1);
    assert_eq!(result.actions_taken(), 1);
    assert_eq!(result.stop_reason(), GoalTurnStopReason::ActionFailed);
    assert!(matches!(
        result.outcome(),
        Some(TurnOutcome::Failure { detail })
            if detail.contains("path must stay inside the current directory")
    ));
    assert!(matches!(
        result.observations(),
        [WorkspaceObservation::DirectoryCreationFailed { path, .. }]
            if path == Path::new("../must-not-exist")
    ));
    assert!(!workspace
        .path()
        .parent()
        .unwrap()
        .join("must-not-exist")
        .exists());

    let task = session.get_task(task_id).unwrap();
    let turn = task.get_turn(turn_id).unwrap();
    assert_eq!(turn.state(), TurnState::Failed);
    assert_eq!(turn.outcome(), result.outcome());
    assert_eq!(
        turn.activity_history(),
        [TurnActivitySummary::ActionFailed {
            action: TurnActivityAction::CreateDirectory,
        }]
    );
    assert_eq!(
        task.activity_history()[0].summary(),
        turn.activity_history()[0]
    );
    assert!(!format!("{:?}", task.activity_history()).contains("must-not-exist"));
}

#[test]
fn single_action_directory_failure_returns_failed_observation_and_outcome() {
    let workspace = TempDir::new();
    let goal = "Reject a directory with a missing parent";
    let mut session = TaskSession::new();
    let (task_id, turn_id) =
        with_current_dir(workspace.path(), || running_turn(&mut session, goal));
    let mut decision_count = 0;
    let mut decisions = |_: &str| {
        decision_count += 1;
        WorkspaceAction::CreateDirectory {
            path: PathBuf::from("missing-parent/private-directory"),
        }
    };

    let result = with_current_dir(workspace.path(), || {
        run_goal_turn(&mut session, task_id, turn_id, goal, &mut decisions)
    });

    assert!(
        result.is_ok(),
        "expected a failed turn result, got {result:?}"
    );
    let result = result.unwrap();
    assert_eq!(decision_count, 1);
    assert_eq!(result.actions_taken(), 1);
    assert_eq!(result.stop_reason(), GoalTurnStopReason::ActionFailed);
    let [WorkspaceObservation::DirectoryCreationFailed { path, error }] = result.observations()
    else {
        panic!("expected one failed directory observation");
    };
    assert_eq!(path, Path::new("missing-parent/private-directory"));
    let Some(TurnOutcome::Failure { detail }) = result.outcome() else {
        panic!("expected a failed turn outcome");
    };
    assert_eq!(detail, &error.to_string());
    assert!(!workspace
        .path()
        .join("missing-parent/private-directory")
        .exists());

    let task = session.get_task(task_id).unwrap();
    let turn = task.get_turn(turn_id).unwrap();
    assert_eq!(turn.state(), TurnState::Failed);
    assert_eq!(turn.outcome(), result.outcome());
    assert_eq!(
        turn.activity_history(),
        [TurnActivitySummary::ActionFailed {
            action: TurnActivityAction::CreateDirectory,
        }]
    );
    assert!(!format!("{:?}", task.activity_history()).contains("private-directory"));
    assert!(!format!("{:?}", task.history()).contains("missing-parent"));
}

#[test]
fn bounded_goal_turn_replaces_unique_text_and_retains_only_metadata() {
    let workspace = TempDir::new();
    let match_text = "PRIVATE_MATCH_71";
    let replacement_text = "PRIVATE_REPLACEMENT_83";
    fs::write(
        workspace.path().join("note.txt"),
        format!("before {match_text} after"),
    )
    .unwrap();
    let mut session = TaskSession::new();
    let (task_id, turn_id) = with_current_dir(workspace.path(), || {
        running_turn(&mut session, "Replace one exact phrase")
    });
    let mut decisions_called = 0;
    let mut decisions = |_goal: &str, observations: &[WorkspaceObservation]| {
        decisions_called += 1;
        if observations.is_empty() {
            WorkspaceAction::ReplaceText {
                path: PathBuf::from("note.txt"),
                match_text: match_text.to_owned(),
                replacement_text: replacement_text.to_owned(),
            }
        } else {
            WorkspaceAction::Complete {
                result: "replacement finished".to_owned(),
            }
        }
    };

    let result = run_goal_turn_with_budget(
        &mut session,
        task_id,
        turn_id,
        "Replace one exact phrase",
        3,
        &mut decisions,
    )
    .unwrap();

    assert_eq!(decisions_called, 2);
    assert_eq!(result.actions_taken(), 2);
    assert_eq!(result.stop_reason(), GoalTurnStopReason::Completed);
    assert_eq!(
        fs::read_to_string(workspace.path().join("note.txt")).unwrap(),
        format!("before {replacement_text} after")
    );
    assert_eq!(
        result.observations(),
        &[WorkspaceObservation::TextReplaced {
            path: PathBuf::from("note.txt"),
            bytes_written: format!("before {replacement_text} after").len(),
        }]
    );
    let task = session.get_task(task_id).unwrap();
    let turn = task.get_turn(turn_id).unwrap();
    let activity = [
        TurnActivitySummary::TextReplaced {
            bytes_written: format!("before {replacement_text} after").len(),
        },
        TurnActivitySummary::Completed,
    ];
    assert_eq!(turn.activity_history(), activity);
    assert_eq!(
        task.activity_history()
            .iter()
            .map(|event| event.summary())
            .collect::<Vec<_>>(),
        activity
    );
    let retained = format!(
        "{:?} {:?} {:?}",
        result.observations(),
        result.outcome(),
        turn.activity_history()
    );
    assert!(!retained.contains(match_text));
    assert!(!retained.contains(replacement_text));
}

#[test]
fn failed_replacement_consumes_one_action_records_metadata_and_stops_decisions() {
    let workspace = TempDir::new();
    let match_text = "PRIVATE_MATCH_92";
    let replacement_text = "PRIVATE_REPLACEMENT_47";
    fs::write(
        workspace.path().join("note.txt"),
        format!("{match_text} {match_text}"),
    )
    .unwrap();
    let mut session = TaskSession::new();
    let (task_id, turn_id) = with_current_dir(workspace.path(), || {
        running_turn(&mut session, "Reject an ambiguous replacement")
    });
    let mut decisions_called = 0;
    let mut decisions = |_goal: &str, _observations: &[WorkspaceObservation]| {
        decisions_called += 1;
        WorkspaceAction::ReplaceText {
            path: PathBuf::from("note.txt"),
            match_text: match_text.to_owned(),
            replacement_text: replacement_text.to_owned(),
        }
    };

    let result = run_goal_turn_with_budget(
        &mut session,
        task_id,
        turn_id,
        "Reject an ambiguous replacement",
        3,
        &mut decisions,
    )
    .unwrap();

    assert_eq!(decisions_called, 1);
    assert_eq!(result.actions_taken(), 1);
    assert_eq!(result.stop_reason(), GoalTurnStopReason::ActionFailed);
    assert!(matches!(
        result.observations(),
        [WorkspaceObservation::TextReplacementFailed {
            path,
            error: GoalTurnError::WorkspaceReplace(
                rejentt::task_lifecycle::WorkspaceReplaceError::File { message }
            ),
        }] if path == &PathBuf::from("note.txt")
            && message.contains("match text is ambiguous")
    ));
    let retained = format!(
        "{:?} {:?} {:?}",
        result.observations(),
        result.outcome(),
        session.get_task(task_id).unwrap().activity_history()
    );
    assert!(!retained.contains(match_text));
    assert!(!retained.contains(replacement_text));
    assert_eq!(
        fs::read_to_string(workspace.path().join("note.txt")).unwrap(),
        format!("{match_text} {match_text}")
    );
    let task = session.get_task(task_id).unwrap();
    let turn = task.get_turn(turn_id).unwrap();
    assert_eq!(turn.state(), TurnState::Failed);
    assert_eq!(
        turn.activity_history(),
        [TurnActivitySummary::ActionFailed {
            action: TurnActivityAction::ReplaceText,
        }]
    );
    assert_eq!(
        task.activity_history()[0].summary(),
        turn.activity_history()[0]
    );
}

#[test]
fn bounded_goal_turn_searches_once_and_retains_only_location_metadata() {
    let workspace = TempDir::new();
    let query = "PRIVATE_SEARCH_QUERY_83";
    fs::write(
        workspace.path().join("note.txt"),
        format!("private line\n{query} matched text\n"),
    )
    .unwrap();
    let goal = "Find the requested literal";
    let mut session = TaskSession::new();
    let (task_id, turn_id) =
        with_current_dir(workspace.path(), || running_turn(&mut session, goal));
    let mut decisions = [
        WorkspaceAction::SearchText {
            directory: PathBuf::from("."),
            query: query.to_owned(),
        },
        WorkspaceAction::Complete {
            result: "finished".to_owned(),
        },
    ]
    .into_iter();
    let mut decision_count = 0;
    let mut source = |_: &str, _: &[WorkspaceObservation]| {
        decision_count += 1;
        decisions.next().unwrap()
    };

    let result =
        run_goal_turn_with_budget(&mut session, task_id, turn_id, goal, 3, &mut source).unwrap();

    assert_eq!(decision_count, 2);
    assert_eq!(result.actions_taken(), 2);
    assert_eq!(
        result.observations(),
        [WorkspaceObservation::TextSearched {
            directory: PathBuf::from("."),
            locations: vec![WorkspaceSearchLocation {
                path: PathBuf::from("note.txt"),
                line: 2,
            }],
        }]
    );
    assert_eq!(
        session
            .get_task(task_id)
            .unwrap()
            .get_turn(turn_id)
            .unwrap()
            .activity_history(),
        [
            TurnActivitySummary::TextSearched { location_count: 1 },
            TurnActivitySummary::Completed,
        ]
    );
    assert!(!format!("{:?}", result.observations()).contains(query));
    assert!(!format!("{:?}", result.observations()).contains("private line"));
    assert!(!format!("{:?}", result.observations()).contains("matched text"));
    assert!(!format!(
        "{:?}",
        session.get_task(task_id).unwrap().activity_history()
    )
    .contains(query));
}

#[test]
fn failed_search_records_one_failure_and_does_not_request_another_decision() {
    let workspace = TempDir::new();
    let query = "PRIVATE_FAILED_SEARCH_QUERY_47";
    fs::write(
        workspace.path().join("invalid.txt"),
        [b"private contents ".as_slice(), &[0xff]].concat(),
    )
    .unwrap();
    let goal = "Reject invalid UTF-8 search input";
    let mut session = TaskSession::new();
    let (task_id, turn_id) =
        with_current_dir(workspace.path(), || running_turn(&mut session, goal));
    let mut decision_count = 0;
    let mut source = |_: &str, _: &[WorkspaceObservation]| {
        decision_count += 1;
        WorkspaceAction::SearchText {
            directory: PathBuf::from("."),
            query: query.to_owned(),
        }
    };

    let result =
        run_goal_turn_with_budget(&mut session, task_id, turn_id, goal, 3, &mut source).unwrap();

    assert_eq!(decision_count, 1);
    assert_eq!(result.actions_taken(), 1);
    assert_eq!(result.stop_reason(), GoalTurnStopReason::ActionFailed);
    assert_eq!(
        result.outcome(),
        Some(&TurnOutcome::Failure {
            detail: "workspace text search failed: file is not valid UTF-8".to_owned(),
        })
    );
    assert!(matches!(
        result.observations(),
        [WorkspaceObservation::TextSearchFailed { .. }]
    ));
    let turn = session
        .get_task(task_id)
        .unwrap()
        .get_turn(turn_id)
        .unwrap();
    assert_eq!(
        turn.activity_history(),
        [TurnActivitySummary::ActionFailed {
            action: TurnActivityAction::SearchText,
        }]
    );
    assert!(!format!("{:?}", result.observations()).contains(query));
    assert!(!format!("{:?}", turn.activity_history()).contains(query));
}

#[test]
fn bounded_goal_turn_tree_searches_once_and_retains_only_location_metadata() {
    let workspace = TempDir::new();
    let query = "PRIVATE_TREE_SEARCH_QUERY_83";
    fs::create_dir_all(workspace.path().join("nested")).unwrap();
    fs::write(
        workspace.path().join("nested/note.txt"),
        format!("private line\n{query} matched text\n"),
    )
    .unwrap();
    let goal = "Find the requested literal recursively";
    let mut session = TaskSession::new();
    let (task_id, turn_id) =
        with_current_dir(workspace.path(), || running_turn(&mut session, goal));
    let mut decisions = [
        WorkspaceAction::SearchTreeText {
            directory: PathBuf::from("."),
            query: query.to_owned(),
        },
        WorkspaceAction::Complete {
            result: "finished".to_owned(),
        },
    ]
    .into_iter();
    let mut decision_count = 0;
    let mut source = |_: &str, _: &[WorkspaceObservation]| {
        decision_count += 1;
        decisions.next().unwrap()
    };

    let result =
        run_goal_turn_with_budget(&mut session, task_id, turn_id, goal, 3, &mut source).unwrap();

    assert_eq!(decision_count, 2);
    assert_eq!(result.actions_taken(), 2);
    assert_eq!(
        result.observations(),
        [WorkspaceObservation::TreeTextSearched {
            directory: PathBuf::from("."),
            locations: vec![WorkspaceSearchLocation {
                path: PathBuf::from("nested/note.txt"),
                line: 2,
            }],
        }]
    );
    assert_eq!(
        session
            .get_task(task_id)
            .unwrap()
            .get_turn(turn_id)
            .unwrap()
            .activity_history(),
        [
            TurnActivitySummary::TreeTextSearched { location_count: 1 },
            TurnActivitySummary::Completed,
        ]
    );
    assert!(!format!("{:?}", result.observations()).contains(query));
    assert!(!format!("{:?}", result.observations()).contains("private line"));
    assert!(!format!("{:?}", result.observations()).contains("matched text"));
    assert!(!format!(
        "{:?}",
        session.get_task(task_id).unwrap().activity_history()
    )
    .contains(query));
}

#[test]
fn failed_tree_search_records_one_failure_and_stops_without_another_decision() {
    let workspace = TempDir::new();
    let query = "PRIVATE_FAILED_TREE_SEARCH_QUERY_47";
    fs::create_dir_all(workspace.path().join("nested")).unwrap();
    fs::write(
        workspace.path().join("nested/invalid.txt"),
        [b"private contents ".as_slice(), &[0xff]].concat(),
    )
    .unwrap();
    let goal = "Reject invalid UTF-8 recursive search input";
    let mut session = TaskSession::new();
    let (task_id, turn_id) =
        with_current_dir(workspace.path(), || running_turn(&mut session, goal));
    let mut decision_count = 0;
    let mut source = |_: &str, _: &[WorkspaceObservation]| {
        decision_count += 1;
        WorkspaceAction::SearchTreeText {
            directory: PathBuf::from("."),
            query: query.to_owned(),
        }
    };

    let result =
        run_goal_turn_with_budget(&mut session, task_id, turn_id, goal, 3, &mut source).unwrap();

    assert_eq!(decision_count, 1);
    assert_eq!(result.actions_taken(), 1);
    assert_eq!(result.stop_reason(), GoalTurnStopReason::ActionFailed);
    assert_eq!(
        result.outcome(),
        Some(&TurnOutcome::Failure {
            detail: "workspace text search failed: file is not valid UTF-8".to_owned(),
        })
    );
    assert!(matches!(
        result.observations(),
        [WorkspaceObservation::TreeTextSearchFailed { .. }]
    ));
    let turn = session
        .get_task(task_id)
        .unwrap()
        .get_turn(turn_id)
        .unwrap();
    assert_eq!(
        turn.activity_history(),
        [TurnActivitySummary::ActionFailed {
            action: TurnActivityAction::SearchTreeText,
        }]
    );
    assert!(!format!("{:?}", result.observations()).contains(query));
    assert!(!format!("{:?}", result.observations()).contains("private contents"));
    assert!(!format!("{:?}", turn.activity_history()).contains(query));
}

#[test]
fn bounded_goal_turn_creation_counts_toward_action_budget() {
    let workspace = TempDir::new();
    let contents = "private file text";
    let mut session = TaskSession::new();
    let (task_id, turn_id) = with_current_dir(workspace.path(), || {
        running_turn(&mut session, "Create one file within the budget")
    });
    let mut decisions = 0;
    let mut decision_source = |_goal: &str, _observations: &[WorkspaceObservation]| {
        decisions += 1;
        WorkspaceAction::CreateFile {
            path: PathBuf::from("created.txt"),
            contents: contents.to_owned(),
        }
    };

    let result = run_goal_turn_with_budget(
        &mut session,
        task_id,
        turn_id,
        "Create one file within the budget",
        1,
        &mut decision_source,
    )
    .unwrap();

    assert_eq!(decisions, 1);
    assert_eq!(result.actions_taken(), 1);
    assert_eq!(
        result.stop_reason(),
        GoalTurnStopReason::ActionBudgetExhausted
    );
    assert_eq!(
        result.observations(),
        &[WorkspaceObservation::FileCreated {
            path: PathBuf::from("created.txt"),
            bytes_written: contents.len(),
        }]
    );
    assert_eq!(
        result.outcome(),
        Some(&TurnOutcome::Failure {
            detail: "action budget exhausted after 1 actions".to_owned(),
        })
    );
    assert_eq!(
        fs::read_to_string(workspace.path().join("created.txt")).unwrap(),
        contents
    );
    let task = session.get_task(task_id).unwrap();
    let turn = task.get_turn(turn_id).unwrap();
    assert_eq!(turn.state(), TurnState::Failed);
    assert_eq!(turn.outcome(), result.outcome());
    assert_eq!(
        turn.activity_history(),
        [
            TurnActivitySummary::FileCreated {
                bytes_written: contents.len(),
            },
            TurnActivitySummary::BudgetExhausted { actions: 1 },
        ]
    );
    assert!(!format!("{:?}", turn.activity_history()).contains(contents));
    assert_eq!(
        task.activity_history()
            .iter()
            .map(|event| event.summary())
            .collect::<Vec<_>>(),
        turn.activity_history()
    );
    assert_eq!(
        task.history().last().unwrap().transition(),
        TaskHistoryTransition::Turn {
            turn_id,
            previous_state: TurnState::Running,
            new_state: TurnState::Failed,
        }
    );
}

#[test]
fn bounded_goal_turn_rejects_unsafe_file_creation_and_records_failure() {
    let root = TempDir::new();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let outside_file = root.path().join("outside.txt");
    let mut session = TaskSession::new();
    let (task_id, turn_id) = with_current_dir(&workspace, || {
        running_turn(&mut session, "Create a safe file")
    });
    let mut decisions =
        |_goal: &str, _observations: &[WorkspaceObservation]| WorkspaceAction::CreateFile {
            path: PathBuf::from("../outside.txt"),
            contents: "must not be written".to_owned(),
        };

    let result = run_goal_turn_with_budget(
        &mut session,
        task_id,
        turn_id,
        "Create a safe file",
        2,
        &mut decisions,
    )
    .unwrap();

    assert_eq!(result.actions_taken(), 1);
    assert_eq!(result.stop_reason(), GoalTurnStopReason::ActionFailed);
    assert!(matches!(
        result.observations(),
        [WorkspaceObservation::FileCreationFailed {
            path,
            error: rejentt::agent_loop::GoalTurnError::WorkspaceWrite(
                WorkspaceWriteError::File { message }
            ),
        }] if path == &PathBuf::from("../outside.txt")
            && message.contains("path must stay inside the current directory")
    ));
    assert!(!format!("{:?}", result.observations()).contains("must not be written"));
    assert!(!outside_file.exists());

    let task = session.get_task(task_id).unwrap();
    let turn = task.get_turn(turn_id).unwrap();
    assert_eq!(turn.state(), TurnState::Failed);
    assert_eq!(turn.outcome(), result.outcome());
    assert!(matches!(
        result.outcome(),
        Some(TurnOutcome::Failure { detail })
            if detail.contains("path must stay inside the current directory")
    ));
    assert_eq!(
        turn.activity_history(),
        [TurnActivitySummary::ActionFailed {
            action: TurnActivityAction::CreateFile,
        }]
    );
    assert_eq!(
        task.activity_history()[0].summary(),
        turn.activity_history()[0]
    );
    assert_eq!(
        task.history().last().unwrap().transition(),
        TaskHistoryTransition::Turn {
            turn_id,
            previous_state: TurnState::Running,
            new_state: TurnState::Failed,
        }
    );
}

#[test]
fn bounded_goal_turn_does_not_overwrite_an_existing_file() {
    let workspace = TempDir::new();
    let path = workspace.path().join("existing.txt");
    fs::write(&path, "original").unwrap();
    let mut session = TaskSession::new();
    let (task_id, turn_id) = with_current_dir(workspace.path(), || {
        running_turn(&mut session, "Do not overwrite the existing file")
    });
    let mut decisions =
        |_goal: &str, _observations: &[WorkspaceObservation]| WorkspaceAction::CreateFile {
            path: PathBuf::from("existing.txt"),
            contents: "replacement".to_owned(),
        };

    let result = run_goal_turn_with_budget(
        &mut session,
        task_id,
        turn_id,
        "Do not overwrite the existing file",
        2,
        &mut decisions,
    )
    .unwrap();

    assert_eq!(result.actions_taken(), 1);
    assert_eq!(result.stop_reason(), GoalTurnStopReason::ActionFailed);
    assert!(matches!(
        result.observations(),
        [WorkspaceObservation::FileCreationFailed {
            path,
            error: rejentt::agent_loop::GoalTurnError::WorkspaceWrite(
                WorkspaceWriteError::File { message }
            ),
        }] if path == &PathBuf::from("existing.txt") && message.contains("already exists")
    ));
    assert_eq!(fs::read_to_string(path).unwrap(), "original");
    let turn = session
        .get_task(task_id)
        .unwrap()
        .get_turn(turn_id)
        .unwrap();
    assert_eq!(turn.state(), TurnState::Failed);
    assert_eq!(turn.outcome(), result.outcome());
}

#[test]
fn bounded_goal_turn_cancellation_counts_once_and_keeps_prior_work() {
    let workspace = TempDir::new();
    let mut session = TaskSession::new();
    let (task_id, turn_id) = with_current_dir(workspace.path(), || {
        running_turn(&mut session, "Create then cancel")
    });
    let mut decision_calls = 0;
    let mut decisions = |_goal: &str, observations: &[WorkspaceObservation]| {
        decision_calls += 1;
        match observations.len() {
            0 => WorkspaceAction::CreateFile {
                path: PathBuf::from("kept.txt"),
                contents: "kept contents".to_owned(),
            },
            1 => WorkspaceAction::Cancel,
            _ => WorkspaceAction::CreateFile {
                path: PathBuf::from("must-not-be-created.txt"),
                contents: "ignored".to_owned(),
            },
        }
    };

    let result = run_goal_turn_with_budget(
        &mut session,
        task_id,
        turn_id,
        "Create then cancel",
        3,
        &mut decisions,
    )
    .unwrap();

    assert_eq!(decision_calls, 2);
    assert_eq!(result.actions_taken(), 2);
    assert_eq!(result.stop_reason(), GoalTurnStopReason::Cancelled);
    assert_eq!(result.outcome(), None);
    assert_eq!(
        result.observations(),
        &[WorkspaceObservation::FileCreated {
            path: PathBuf::from("kept.txt"),
            bytes_written: 13,
        }]
    );
    assert_eq!(
        fs::read_to_string(workspace.path().join("kept.txt")).unwrap(),
        "kept contents"
    );
    assert!(!workspace.path().join("must-not-be-created.txt").exists());

    let task = session.get_task(task_id).unwrap();
    let turn = task.get_turn(turn_id).unwrap();
    assert_eq!(task.state(), TaskState::Cancelled);
    assert_eq!(turn.state(), TurnState::Cancelled);
    assert_eq!(turn.outcome(), None);
    assert_eq!(
        turn.activity_history(),
        [
            TurnActivitySummary::FileCreated { bytes_written: 13 },
            TurnActivitySummary::Cancelled,
        ]
    );
    assert_eq!(
        task.history()[task.history().len() - 2].transition(),
        TaskHistoryTransition::Turn {
            turn_id,
            previous_state: TurnState::Running,
            new_state: TurnState::Cancelled,
        }
    );
    assert_eq!(
        task.history().last().unwrap().transition(),
        TaskHistoryTransition::Task {
            previous_state: TaskState::Running,
            new_state: TaskState::Cancelled,
        }
    );
}

#[test]
fn bounded_goal_turn_stops_when_the_action_budget_is_exhausted() {
    let workspace = TempDir::new();
    fs::write(workspace.path().join("note.txt"), "observation").unwrap();
    let mut session = TaskSession::new();
    let (task_id, turn_id) = with_current_dir(workspace.path(), || {
        running_turn(&mut session, "Read repeatedly")
    });
    let mut decision_inputs = Vec::new();
    let mut decisions = |goal: &str, observations: &[WorkspaceObservation]| {
        decision_inputs.push((goal.to_owned(), observations.to_vec()));
        WorkspaceAction::ReadFile {
            path: PathBuf::from("note.txt"),
        }
    };

    let result = run_goal_turn_with_budget(
        &mut session,
        task_id,
        turn_id,
        "Read repeatedly",
        2,
        &mut decisions,
    )
    .unwrap();

    assert_eq!(decision_inputs.len(), 2);
    assert_eq!(decision_inputs[0].1.len(), 0);
    assert_eq!(decision_inputs[1].1.len(), 1);
    assert_eq!(result.actions_taken(), 2);
    assert_eq!(result.observations().len(), 2);
    assert_eq!(
        result.stop_reason(),
        GoalTurnStopReason::ActionBudgetExhausted
    );
    let expected_outcome = TurnOutcome::Failure {
        detail: "action budget exhausted after 2 actions".to_owned(),
    };
    let expected_activity = [
        TurnActivitySummary::FileRead { bytes_read: 11 },
        TurnActivitySummary::FileRead { bytes_read: 11 },
        TurnActivitySummary::BudgetExhausted { actions: 2 },
    ];
    assert_eq!(result.outcome(), Some(&expected_outcome));
    let task = session.get_task(task_id).unwrap();
    let turn = task.get_turn(turn_id).unwrap();
    assert_eq!(turn.state(), TurnState::Failed);
    assert_eq!(turn.outcome(), Some(&expected_outcome));
    assert_eq!(turn.activity_history(), expected_activity);
    assert_eq!(
        task.activity_history()
            .iter()
            .map(|event| event.summary())
            .collect::<Vec<_>>(),
        expected_activity
    );
    assert_eq!(
        task.history().last().unwrap().transition(),
        TaskHistoryTransition::Turn {
            turn_id,
            previous_state: TurnState::Running,
            new_state: TurnState::Failed,
        }
    );
}

#[test]
fn bounded_goal_turn_returns_safe_action_failures_as_observations() {
    let root = TempDir::new();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let outside_file = root.path().join("outside.txt");
    fs::write(&outside_file, "stay outside").unwrap();
    let mut session = TaskSession::new();
    let (task_id, turn_id) =
        with_current_dir(&workspace, || running_turn(&mut session, "Read one file"));
    let mut decisions =
        |_goal: &str, _observations: &[WorkspaceObservation]| WorkspaceAction::ReadFile {
            path: PathBuf::from("../outside.txt"),
        };

    let result = run_goal_turn_with_budget(
        &mut session,
        task_id,
        turn_id,
        "Read one file",
        2,
        &mut decisions,
    )
    .unwrap();

    assert_eq!(result.actions_taken(), 1);
    assert_eq!(result.stop_reason(), GoalTurnStopReason::ActionFailed);
    assert!(matches!(
        result.observations(),
        [WorkspaceObservation::ActionFailed {
            error: rejentt::agent_loop::GoalTurnError::WorkspaceRead(
                WorkspaceReadError::File { message }
            ),
            ..
        }] if message.contains("path must stay inside the current directory")
    ));
    assert!(matches!(
        result.outcome(),
        Some(TurnOutcome::Failure { detail })
            if detail.contains("path must stay inside the current directory")
    ));
    let task = session.get_task(task_id).unwrap();
    let turn = task.get_turn(turn_id).unwrap();
    assert_eq!(turn.state(), TurnState::Failed);
    assert_eq!(turn.outcome(), result.outcome());
    let expected_activity = TurnActivitySummary::ActionFailed {
        action: TurnActivityAction::ReadFile,
    };
    assert_eq!(turn.activity_history(), [expected_activity]);
    assert_eq!(task.activity_history()[0].summary(), expected_activity);
    assert_eq!(fs::read_to_string(outside_file).unwrap(), "stay outside");
}

#[test]
fn bounded_goal_turn_records_unsupported_action_failure_without_action_details() {
    let workspace = TempDir::new();
    let mut session = TaskSession::new();
    let (task_id, turn_id) = with_current_dir(workspace.path(), || {
        running_turn(&mut session, "Perform a supported action")
    });
    let mut decisions =
        |_goal: &str, _observations: &[WorkspaceObservation]| WorkspaceAction::Unsupported {
            action: "write_file secret.txt".to_owned(),
        };

    let result = run_goal_turn_with_budget(
        &mut session,
        task_id,
        turn_id,
        "Perform a supported action",
        2,
        &mut decisions,
    )
    .unwrap();

    assert_eq!(result.stop_reason(), GoalTurnStopReason::ActionFailed);
    let task = session.get_task(task_id).unwrap();
    let turn = task.get_turn(turn_id).unwrap();
    assert_eq!(
        turn.activity_history(),
        [TurnActivitySummary::ActionFailed {
            action: TurnActivityAction::Unsupported,
        }]
    );
    assert_eq!(turn.state(), TurnState::Failed);
    assert_eq!(turn.outcome(), result.outcome());
    assert!(matches!(
        task.history().last().unwrap().transition(),
        TaskHistoryTransition::Turn {
            turn_id: recorded_turn_id,
            previous_state: TurnState::Running,
            new_state: TurnState::Failed,
        } if recorded_turn_id == turn_id
    ));
}

#[test]
fn bounded_goal_turn_validates_ownership_and_state_before_deciding() {
    let workspace = TempDir::new();
    let mut session = TaskSession::new();
    let (task_id, turn_id) = with_current_dir(workspace.path(), || {
        let task = session.create_task("Pending task");
        let task_id = task.id();
        let turn_id = task.create_turn().unwrap();
        (task_id, turn_id)
    });
    let (second_task_id, foreign_turn_id) = with_current_dir(workspace.path(), || {
        running_turn(&mut session, "Second task")
    });
    let history = session.get_task(task_id).unwrap().history().to_vec();
    let activity_history = session
        .get_task(task_id)
        .unwrap()
        .activity_history()
        .to_vec();
    let second_history = session.get_task(second_task_id).unwrap().history().to_vec();
    let second_activity_history = session
        .get_task(second_task_id)
        .unwrap()
        .activity_history()
        .to_vec();
    let decision_calls = std::cell::Cell::new(0);
    let mut decisions = |_goal: &str, _observations: &[WorkspaceObservation]| {
        decision_calls.set(decision_calls.get() + 1);
        WorkspaceAction::CreateFile {
            path: PathBuf::from("must-not-be-created.txt"),
            contents: "must not be written".to_owned(),
        }
    };

    let error = run_goal_turn_with_budget(
        &mut session,
        task_id,
        turn_id,
        "Complete this turn",
        2,
        &mut decisions,
    )
    .unwrap_err();

    assert!(matches!(
        error,
        rejentt::agent_loop::GoalTurnError::WorkspaceRead(
            WorkspaceReadError::TurnNotRunning {
                turn_id: actual_turn_id,
                state: TurnState::Pending,
            }
        ) if actual_turn_id == turn_id
    ));
    let task = session.get_task(task_id).unwrap();
    assert_eq!(task.history(), history);
    assert_eq!(task.activity_history(), activity_history);
    assert_eq!(task.get_turn(turn_id).unwrap().state(), TurnState::Pending);
    assert_eq!(task.get_turn(turn_id).unwrap().outcome(), None);
    assert!(task
        .get_turn(turn_id)
        .unwrap()
        .activity_history()
        .is_empty());
    assert!(!workspace.path().join("must-not-be-created.txt").exists());

    let error = run_goal_turn_with_budget(
        &mut session,
        task_id,
        foreign_turn_id,
        "Run only for the owner",
        2,
        &mut decisions,
    )
    .unwrap_err();

    assert!(matches!(
        error,
        rejentt::agent_loop::GoalTurnError::WorkspaceRead(
            WorkspaceReadError::ForeignTurn {
                task_id: requested_task_id,
                turn_id: actual_turn_id,
                owner_task_id,
            }
        ) if requested_task_id == task_id
            && actual_turn_id == foreign_turn_id
            && owner_task_id == second_task_id
    ));
    assert_eq!(decision_calls.get(), 0);
    assert!(!workspace.path().join("must-not-be-created.txt").exists());
    assert_eq!(session.get_task(task_id).unwrap().history(), history);
    assert_eq!(
        session.get_task(task_id).unwrap().activity_history(),
        activity_history
    );
    assert_eq!(
        session.get_task(second_task_id).unwrap().history(),
        second_history
    );
    assert_eq!(
        session.get_task(second_task_id).unwrap().activity_history(),
        second_activity_history
    );
    let foreign_turn = session
        .get_task(second_task_id)
        .unwrap()
        .get_turn(foreign_turn_id)
        .unwrap();
    assert_eq!(foreign_turn.state(), TurnState::Running);
    assert_eq!(foreign_turn.outcome(), None);
    assert!(foreign_turn.activity_history().is_empty());
}

struct MultiActionTaskCaller {
    query: &'static str,
    match_text: &'static str,
    replacement_text: &'static str,
    selections: usize,
}

impl BoundedDecisionSource for MultiActionTaskCaller {
    fn choose_action(
        &mut self,
        _goal: &str,
        observations: &[WorkspaceObservation],
    ) -> WorkspaceAction {
        self.selections += 1;
        let unsupported = || WorkspaceAction::Unsupported {
            action: "unexpected observation sequence".to_owned(),
        };

        match observations {
            [] => WorkspaceAction::SearchTreeText {
                directory: PathBuf::from("."),
                query: self.query.to_owned(),
            },
            [WorkspaceObservation::TreeTextSearched { locations, .. }] => {
                let Some(location) = locations.first() else {
                    return unsupported();
                };
                WorkspaceAction::ReadRange {
                    path: location.path.clone(),
                    start_line: location.line,
                    max_lines: 2,
                }
            }
            [WorkspaceObservation::TreeTextSearched { locations, .. }, WorkspaceObservation::FileRangeRead { path, excerpt, .. }] =>
            {
                let Some(location) = locations.first() else {
                    return unsupported();
                };
                if path != &location.path || !excerpt.contains(self.match_text) {
                    return unsupported();
                }
                WorkspaceAction::ReplaceText {
                    path: location.path.clone(),
                    match_text: self.match_text.to_owned(),
                    replacement_text: self.replacement_text.to_owned(),
                }
            }
            [WorkspaceObservation::TreeTextSearched { locations, .. }, WorkspaceObservation::FileRangeRead { .. }, WorkspaceObservation::TextReplaced { path, .. }] =>
            {
                let Some(location) = locations.first() else {
                    return unsupported();
                };
                if path != &location.path {
                    return unsupported();
                }
                WorkspaceAction::CreateDirectory {
                    path: PathBuf::from("derived"),
                }
            }
            [WorkspaceObservation::TreeTextSearched { locations, .. }, WorkspaceObservation::FileRangeRead { excerpt, .. }, WorkspaceObservation::TextReplaced {
                path: replaced_path,
                bytes_written,
            }, WorkspaceObservation::DirectoryCreated { path: directory }] => {
                let Some(location) = locations.first() else {
                    return unsupported();
                };
                if replaced_path != &location.path || directory != Path::new("derived") {
                    return unsupported();
                }
                WorkspaceAction::CreateFile {
                    path: PathBuf::from("derived/result.txt"),
                    contents: format!(
                        "source={}:{}\nexcerpt_bytes={}\nreplacement_bytes={}\n",
                        location.path.display(),
                        location.line,
                        excerpt.len(),
                        bytes_written,
                    ),
                }
            }
            [WorkspaceObservation::TreeTextSearched { .. }, WorkspaceObservation::FileRangeRead { .. }, WorkspaceObservation::TextReplaced { .. }, WorkspaceObservation::DirectoryCreated { .. }, WorkspaceObservation::FileCreated { path, .. }]
                if path == Path::new("derived/result.txt") =>
            {
                WorkspaceAction::Complete {
                    result: "updated the selected file and wrote its derived result".to_owned(),
                }
            }
            _ => unsupported(),
        }
    }
}

#[test]
fn bounded_task_composes_search_read_replace_create_and_completion() {
    const QUERY: &str = "PRIVATE_SEARCH_QUERY_284";
    const MATCH_TEXT: &str = "PRIVATE_OLD_MATCH_284";
    const REPLACEMENT_TEXT: &str = "PRIVATE_REPLACEMENT_284";
    const SELECTED_FILE: &str = "nested/deep/selected.txt";
    const ORIGINAL_FILE: &str =
        "lead\nPRIVATE_SEARCH_QUERY_284\ncontext PRIVATE_OLD_MATCH_284 tail\nend\n";
    const UPDATED_FILE: &str =
        "lead\nPRIVATE_SEARCH_QUERY_284\ncontext PRIVATE_REPLACEMENT_284 tail\nend\n";
    const EXCERPT: &str = "PRIVATE_SEARCH_QUERY_284\ncontext PRIVATE_OLD_MATCH_284 tail";

    let workspace = TempDir::new();
    fs::create_dir_all(workspace.path().join("nested/deep")).unwrap();
    fs::write(workspace.path().join(SELECTED_FILE), ORIGINAL_FILE).unwrap();
    fs::write(
        workspace.path().join("nested/decoy.txt"),
        "PRIVATE_OLD_MATCH_284 is in an unrelated file\n",
    )
    .unwrap();
    fs::write(
        workspace.path().join("unrelated.txt"),
        "UNRELATED_FIXTURE_MUST_REMAIN_UNCHANGED\n",
    )
    .unwrap();

    let goal = "Find and update the matching note, then write a derived result";
    let mut session = TaskSession::new();
    let (task_id, turn_id) =
        with_current_dir(workspace.path(), || running_turn(&mut session, goal));
    let mut caller = MultiActionTaskCaller {
        query: QUERY,
        match_text: MATCH_TEXT,
        replacement_text: REPLACEMENT_TEXT,
        selections: 0,
    };
    let result = with_current_dir(workspace.path(), || {
        run_goal_turn_with_budget(&mut session, task_id, turn_id, goal, 6, &mut caller).unwrap()
    });
    session
        .get_task_mut(task_id)
        .unwrap()
        .transition(TaskState::Succeeded)
        .unwrap();

    let selected_path = PathBuf::from(SELECTED_FILE);
    assert_eq!(caller.selections, 6);
    assert_eq!(result.actions_taken(), caller.selections);
    assert_eq!(result.stop_reason(), GoalTurnStopReason::Completed);
    let expected_outcome = TurnOutcome::Success {
        result: "updated the selected file and wrote its derived result".to_owned(),
    };
    assert_eq!(result.outcome(), Some(&expected_outcome));
    assert_eq!(
        result.observations(),
        [
            WorkspaceObservation::TreeTextSearched {
                directory: PathBuf::from("."),
                locations: vec![WorkspaceSearchLocation {
                    path: selected_path.clone(),
                    line: 2,
                }],
            },
            WorkspaceObservation::FileRangeRead {
                path: selected_path.clone(),
                start_line: 2,
                end_line: 3,
                excerpt: EXCERPT.to_owned(),
            },
            WorkspaceObservation::TextReplaced {
                path: selected_path,
                bytes_written: 71,
            },
            WorkspaceObservation::DirectoryCreated {
                path: PathBuf::from("derived"),
            },
            WorkspaceObservation::FileCreated {
                path: PathBuf::from("derived/result.txt"),
                bytes_written: 72,
            },
        ]
    );
    assert_eq!(
        fs::read_to_string(workspace.path().join(SELECTED_FILE)).unwrap(),
        UPDATED_FILE
    );
    assert_eq!(
        fs::read_to_string(workspace.path().join("derived/result.txt")).unwrap(),
        "source=nested/deep/selected.txt:2\nexcerpt_bytes=59\nreplacement_bytes=71\n"
    );
    assert_eq!(
        fs::read_to_string(workspace.path().join("nested/decoy.txt")).unwrap(),
        "PRIVATE_OLD_MATCH_284 is in an unrelated file\n"
    );
    assert_eq!(
        fs::read_to_string(workspace.path().join("unrelated.txt")).unwrap(),
        "UNRELATED_FIXTURE_MUST_REMAIN_UNCHANGED\n"
    );

    let task = session.get_task(task_id).unwrap();
    let turn = task.get_turn(turn_id).unwrap();
    assert_eq!(task.state(), TaskState::Succeeded);
    assert_eq!(turn.state(), TurnState::Succeeded);
    assert_eq!(turn.outcome(), Some(&expected_outcome));
    assert_eq!(
        turn.events()
            .iter()
            .map(|event| (event.previous_state(), event.new_state()))
            .collect::<Vec<_>>(),
        [
            (TurnState::Pending, TurnState::Running),
            (TurnState::Running, TurnState::Succeeded),
        ]
    );
    assert_eq!(
        task.history()
            .iter()
            .map(|event| event.transition())
            .collect::<Vec<_>>(),
        [
            TaskHistoryTransition::Task {
                previous_state: TaskState::Pending,
                new_state: TaskState::Running,
            },
            TaskHistoryTransition::TurnCreated {
                turn_id,
                initial_state: TurnState::Pending,
            },
            TaskHistoryTransition::Turn {
                turn_id,
                previous_state: TurnState::Pending,
                new_state: TurnState::Running,
            },
            TaskHistoryTransition::Turn {
                turn_id,
                previous_state: TurnState::Running,
                new_state: TurnState::Succeeded,
            },
            TaskHistoryTransition::Task {
                previous_state: TaskState::Running,
                new_state: TaskState::Succeeded,
            },
        ]
    );
    let expected_activity = [
        TurnActivitySummary::TreeTextSearched { location_count: 1 },
        TurnActivitySummary::FileRangeRead {
            start_line: 2,
            end_line: 3,
            bytes_returned: 59,
        },
        TurnActivitySummary::TextReplaced { bytes_written: 71 },
        TurnActivitySummary::DirectoryCreated,
        TurnActivitySummary::FileCreated { bytes_written: 72 },
        TurnActivitySummary::Completed,
    ];
    assert_eq!(turn.activity_history(), expected_activity);
    assert_eq!(
        task.activity_history()
            .iter()
            .map(|event| event.summary())
            .collect::<Vec<_>>(),
        expected_activity
    );
    assert_eq!(
        task.activity_history()
            .iter()
            .map(|event| event.sequence())
            .collect::<Vec<_>>(),
        [1, 2, 3, 4, 5, 6]
    );
    let retained = format!(
        "{:?} {:?} {:?} {:?} {:?}",
        task.activity_history(),
        turn.activity_history(),
        task.history(),
        task.events(),
        turn.events(),
    );
    for sensitive_text in [QUERY, EXCERPT, MATCH_TEXT, REPLACEMENT_TEXT] {
        assert!(
            !retained.contains(sensitive_text),
            "retained history exposed {sensitive_text}"
        );
    }
}
