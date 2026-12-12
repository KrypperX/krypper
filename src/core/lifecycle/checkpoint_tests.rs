use super::*;
use crate::core::task::CorrelatedTurnActivity;
use crate::test_support::CurrentDirGuard;
use proptest::prelude::*;
use std::fs;
use std::sync::Arc;

struct TempWorkspace(crate::test_support::TempDir);

impl TempWorkspace {
    fn new() -> Self {
        Self(crate::test_support::TempDir::with_prefix(
            "rejentt-checkpoint-workspace-",
        ))
    }
}

#[test]
fn checkpoint_preserves_only_metadata_for_workspace_activity() {
    let workspace = TempWorkspace::new();
    let _restore = CurrentDirGuard::enter(workspace.0.path());

    let read_secret = "read_excerpt_sentinel";
    let query_secret = "search_query_sentinel";
    let replacement_match = "replacement_match_sentinel";
    let replacement_secret = "replacement_payload_sentinel";
    let create_secret = "create_payload_sentinel";
    fs::write(
        "source.txt",
        format!("{read_secret} {query_secret} {replacement_match}"),
    )
    .unwrap();

    let mut session = TaskSession::new();
    let task = session.create_task("preserve metadata activity");
    task.transition(TaskState::Running).unwrap();
    let task_id = task.id();
    let turn_id = task.create_turn().unwrap();
    task.transition_turn(turn_id, TurnState::Running).unwrap();

    let read_result = session
        .read_workspace_file(task_id, turn_id, Path::new("source.txt"))
        .unwrap();
    assert!(read_result.contains(read_secret));
    assert_eq!(
        session
            .search_workspace_text(task_id, turn_id, Path::new("."), query_secret)
            .unwrap()
            .len(),
        1
    );
    session
        .create_workspace_file(task_id, turn_id, Path::new("created.txt"), create_secret)
        .unwrap();
    session
        .replace_workspace_text(
            task_id,
            turn_id,
            Path::new("source.txt"),
            replacement_match,
            replacement_secret,
        )
        .unwrap();

    let activity = [
        TurnActivitySummary::FileRead {
            bytes_read: read_result.len(),
        },
        TurnActivitySummary::FileRangeRead {
            start_line: 1,
            end_line: 1,
            bytes_returned: read_result.len(),
        },
        TurnActivitySummary::TextSearched { location_count: 1 },
        TurnActivitySummary::FileCreated {
            bytes_written: create_secret.len(),
        },
        TurnActivitySummary::TextReplaced {
            bytes_written: replacement_secret.len(),
        },
        TurnActivitySummary::OfflineCargoTestFinished {
            filter_hash: Some([7; 32]),
            passed: true,
            retry_any_filter: false,
        },
        TurnActivitySummary::OfflineReadOnlyExecFinished {
            succeeded: true,
            output_bytes: 12,
        },
        TurnActivitySummary::ExtensionCompleted,
        TurnActivitySummary::BudgetExhausted { actions: 5 },
    ];
    session
        .complete_turn_with_activity(
            task_id,
            turn_id,
            TurnOutcome::Failure {
                detail: "action budget exhausted".to_owned(),
            },
            &activity,
        )
        .unwrap();

    let bytes = session.export_checkpoint().unwrap();
    for secret in [
        read_secret,
        query_secret,
        replacement_match,
        replacement_secret,
        create_secret,
    ] {
        assert!(!bytes
            .windows(secret.len())
            .any(|window| window == secret.as_bytes()));
    }

    let restored = TaskSession::restore_checkpoint(&bytes).unwrap();
    let restored_task = restored.get_task(task_id).unwrap();
    let restored_turn = restored_task.get_turn(turn_id).unwrap();
    assert_eq!(restored_task.description(), "preserve metadata activity");
    assert_eq!(
        restored_turn.outcome(),
        Some(&TurnOutcome::Failure {
            detail: "action budget exhausted".to_owned()
        })
    );
    assert_eq!(restored_turn.activity_history(), activity);
    let restored_summaries: Vec<_> = restored_task
        .activity_history()
        .iter()
        .map(TaskActivityEvent::summary)
        .collect();
    assert_eq!(restored_summaries, activity);
    assert!(restored_task
        .activity_history()
        .iter()
        .enumerate()
        .all(|(index, event)| event.sequence() == index as u64 + 1));
    assert_eq!(fs::read_to_string("created.txt").unwrap(), create_secret);
    assert_eq!(
        fs::read_to_string("source.txt").unwrap(),
        format!("{read_secret} {query_secret} {replacement_secret}")
    );
}

#[test]
fn task_activity_call_id_stays_on_its_summary_position() {
    let workspace = TempWorkspace::new();
    let mut session = TaskSession::new_in_workspace(workspace.0.path()).unwrap();
    let task_id = session.create_task("correlate one activity").id();
    session
        .get_task_mut(task_id)
        .unwrap()
        .transition(TaskState::Running)
        .unwrap();

    let turn_id = {
        let task = session.get_task_mut(task_id).unwrap();
        let turn_id = task.create_turn().unwrap();
        task.transition_turn(turn_id, TurnState::Running).unwrap();
        turn_id
    };
    let summaries = [
        TurnActivitySummary::FileRead { bytes_read: 17 },
        TurnActivitySummary::TextSearched { location_count: 2 },
        TurnActivitySummary::Completed,
    ];
    session
        .complete_turn_with_correlated_activity(
            task_id,
            turn_id,
            TurnOutcome::Success {
                result: "completed".to_owned(),
            },
            &[
                CorrelatedTurnActivity {
                    summary: summaries[0],
                    tool_call_id: Some(crate::ToolCallId::parse("call-first").unwrap()),
                },
                CorrelatedTurnActivity {
                    summary: summaries[1],
                    tool_call_id: None,
                },
                CorrelatedTurnActivity {
                    summary: summaries[2],
                    tool_call_id: None,
                },
            ],
        )
        .unwrap();

    let legacy_turn_id = {
        let task = session.get_task_mut(task_id).unwrap();
        let turn_id = task.create_turn().unwrap();
        task.transition_turn(turn_id, TurnState::Running).unwrap();
        turn_id
    };
    let legacy_summary = TurnActivitySummary::BudgetExhausted { actions: 4 };
    session
        .complete_turn_with_activity(
            task_id,
            legacy_turn_id,
            TurnOutcome::Failure {
                detail: "action budget exhausted".to_owned(),
            },
            &[legacy_summary],
        )
        .unwrap();

    let task = session.get_task(task_id).unwrap();
    let events = task.activity_history();
    assert_eq!(
        events
            .iter()
            .map(TaskActivityEvent::summary)
            .collect::<Vec<_>>(),
        [summaries[0], summaries[1], summaries[2], legacy_summary]
    );
    assert_eq!(
        events
            .iter()
            .map(TaskActivityEvent::sequence)
            .collect::<Vec<_>>(),
        [1, 2, 3, 4]
    );
    assert_eq!(
        events[0].tool_call_id().map(crate::ToolCallId::as_str),
        Some("call-first")
    );
    assert!(events[1..]
        .iter()
        .all(|event| event.tool_call_id().is_none()));
    assert_eq!(
        task.get_turn(turn_id).unwrap().activity_history(),
        &summaries
    );
}

#[test]
fn checkpoint_versions_one_and_two_restore_activity_without_call_ids() {
    let workspace = TempWorkspace::new();
    let mut session = TaskSession::new_in_workspace(workspace.0.path()).unwrap();
    let task_id = session.create_task("restore legacy activity").id();
    let task = session.get_task_mut(task_id).unwrap();
    task.transition(TaskState::Running).unwrap();
    let turn_id = task.create_turn().unwrap();
    task.transition_turn(turn_id, TurnState::Running).unwrap();
    session
        .complete_turn_with_activity(
            task_id,
            turn_id,
            TurnOutcome::Success {
                result: "completed".to_owned(),
            },
            &[TurnActivitySummary::FileRead { bytes_read: 3 }],
        )
        .unwrap();

    let current = session.export_checkpoint().unwrap();
    for version in [1, 2] {
        let mut document: serde_json::Value = serde_json::from_slice(&current).unwrap();
        document["version"] = serde_json::json!(version);
        for event in document["tasks"][0]["activity_history"]
            .as_array_mut()
            .unwrap()
        {
            event.as_object_mut().unwrap().remove("tool_call_id");
        }
        let bytes = serde_json::to_vec(&document).unwrap();
        let restored =
            TaskSession::restore_checkpoint_in_workspace(&bytes, workspace.0.path()).unwrap();
        let event = &restored.get_task(task_id).unwrap().activity_history()[0];
        assert_eq!(
            event.summary(),
            TurnActivitySummary::FileRead { bytes_read: 3 }
        );
        assert!(event.tool_call_id().is_none());
    }
}

#[test]
fn checkpoint_version_three_round_trips_a_valid_call_id() {
    let workspace = TempWorkspace::new();
    let mut session = TaskSession::new_in_workspace(workspace.0.path()).unwrap();
    let task_id = session.create_task("round trip activity ID").id();
    let task = session.get_task_mut(task_id).unwrap();
    task.transition(TaskState::Running).unwrap();
    let turn_id = task.create_turn().unwrap();
    task.transition_turn(turn_id, TurnState::Running).unwrap();
    let summary = TurnActivitySummary::FileRead { bytes_read: 9 };
    session
        .complete_turn_with_correlated_activity(
            task_id,
            turn_id,
            TurnOutcome::Success {
                result: "completed".to_owned(),
            },
            &[CorrelatedTurnActivity {
                summary,
                tool_call_id: Some(crate::ToolCallId::parse("call-round-trip").unwrap()),
            }],
        )
        .unwrap();

    let bytes = session.export_checkpoint().unwrap();
    let document: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(document["version"], 3);
    assert_eq!(
        document["tasks"][0]["activity_history"][0]["tool_call_id"],
        "call-round-trip"
    );

    let restored =
        TaskSession::restore_checkpoint_in_workspace(&bytes, workspace.0.path()).unwrap();
    let event = &restored.get_task(task_id).unwrap().activity_history()[0];
    assert_eq!(event.summary(), summary);
    assert_eq!(
        event.tool_call_id().map(crate::ToolCallId::as_str),
        Some("call-round-trip")
    );
}

#[test]
fn checkpoint_version_three_rejects_an_invalid_call_id() {
    let workspace = TempWorkspace::new();
    let mut session = TaskSession::new_in_workspace(workspace.0.path()).unwrap();
    let task_id = session.create_task("reject invalid activity ID").id();
    let task = session.get_task_mut(task_id).unwrap();
    task.transition(TaskState::Running).unwrap();
    let turn_id = task.create_turn().unwrap();
    task.transition_turn(turn_id, TurnState::Running).unwrap();
    session
        .complete_turn_with_correlated_activity(
            task_id,
            turn_id,
            TurnOutcome::Success {
                result: "completed".to_owned(),
            },
            &[CorrelatedTurnActivity {
                summary: TurnActivitySummary::FileRead { bytes_read: 4 },
                tool_call_id: Some(crate::ToolCallId::parse("call-valid").unwrap()),
            }],
        )
        .unwrap();
    let mut document: serde_json::Value =
        serde_json::from_slice(&session.export_checkpoint().unwrap()).unwrap();
    document["tasks"][0]["activity_history"][0]["tool_call_id"] = serde_json::json!("call/invalid");
    let invalid = serde_json::to_vec(&document).unwrap();

    assert_eq!(
        TaskSession::restore_checkpoint_in_workspace(&invalid, workspace.0.path()).unwrap_err(),
        TaskSessionCheckpointError::InvalidCheckpoint,
    );
}

#[test]
fn restored_tasks_share_workspace_revision_fence_by_identity() {
    let workspace = TempWorkspace::new();
    let session = TaskSession::new_in_workspace(workspace.0.path()).unwrap();
    let mut session = session;
    let first_task_id = session.create_task("first task").id();
    let second_task_id = session.create_task("second task").id();

    let checkpoint = session.export_checkpoint().unwrap();
    let restored =
        TaskSession::restore_checkpoint_in_workspace(&checkpoint, workspace.0.path()).unwrap();
    let first_revision = Arc::clone(&restored.get_task(first_task_id).unwrap().workspace_revision);
    let second_revision = Arc::clone(
        &restored
            .get_task(second_task_id)
            .unwrap()
            .workspace_revision,
    );
    assert!(Arc::ptr_eq(&first_revision, &second_revision));
}

#[test]
fn checkpoint_restore_does_not_restore_full_access_confirmation_or_mode() {
    let workspace = TempWorkspace::new();
    let mut session = TaskSession::new_in_workspace(workspace.0.path()).unwrap();
    let task_id = session.create_task("confirmed task").id();
    session
        .set_task_permission_mode(
            task_id,
            crate::tools::permission_policy::PermissionMode::FullAccess,
            true,
        )
        .unwrap();
    assert!(session.task_has_confirmed_full_access(task_id));

    let checkpoint = session.export_checkpoint().unwrap();
    let serialized = String::from_utf8_lossy(&checkpoint);
    assert!(!serialized.contains("full_access_confirmed"));
    assert!(!serialized.contains("full-access"));

    let restored =
        TaskSession::restore_checkpoint_in_workspace(&checkpoint, workspace.0.path()).unwrap();
    assert!(!restored.task_has_confirmed_full_access(task_id));
    assert!(restored.permission_modes.lock().unwrap().is_empty());
}

#[test]
fn restore_rejects_turn_state_with_inconsistent_outcome() {
    let workspace = TempWorkspace::new();
    let mut session = TaskSession::new_in_workspace(workspace.0.path()).unwrap();
    let task = session.create_task("reject inconsistent turn outcome");
    task.transition(TaskState::Running).unwrap();
    let task_id = task.id();
    let turn_id = task.create_turn().unwrap();
    task.transition_turn(turn_id, TurnState::Running).unwrap();
    session
        .complete_turn(
            task_id,
            turn_id,
            TurnOutcome::Success {
                result: "completed".to_owned(),
            },
        )
        .unwrap();

    let bytes = session.export_checkpoint().unwrap();
    let mut document: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    document["tasks"][0]["turns"][0]["outcome"] = serde_json::json!({
        "kind": "failure",
        "detail": "inconsistent with succeeded state",
    });
    let inconsistent = serde_json::to_vec(&document).unwrap();

    assert_eq!(
        TaskSession::restore_checkpoint_in_workspace(&inconsistent, workspace.0.path())
            .unwrap_err(),
        TaskSessionCheckpointError::InvalidCheckpoint,
    );
}

#[test]
fn restore_reports_consistent_active_running_turn() {
    let workspace = TempWorkspace::new();
    let mut session = TaskSession::new_in_workspace(workspace.0.path()).unwrap();
    let task = session.create_task("report active running turn");
    task.transition(TaskState::Running).unwrap();
    let task_id = task.id();
    let turn_id = task.create_turn().unwrap();

    let bytes = session.export_checkpoint().unwrap();
    let mut document: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let task_id_string = task_id.to_string();
    let turn_id_string = turn_id.to_string();
    document["tasks"][0]["turns"][0]["state"] = serde_json::json!("running");
    document["tasks"][0]["turns"][0]["events"] = serde_json::json!([{
        "task_id": task_id_string,
        "turn_id": turn_id_string,
        "sequence": 1,
        "previous_state": "pending",
        "new_state": "running",
    }]);
    document["tasks"][0]["history"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "task_id": task_id_string,
            "sequence": 3,
            "transition": {
                "kind": "turn",
                "turn_id": turn_id_string,
                "previous_state": "pending",
                "new_state": "running",
            },
        }));
    let consistent_running_turn = serde_json::to_vec(&document).unwrap();

    assert_eq!(
        TaskSession::restore_checkpoint_in_workspace(&consistent_running_turn, workspace.0.path(),)
            .unwrap_err(),
        TaskSessionCheckpointError::RunningTurn { task_id, turn_id },
    );
}

fn checkpoint_description() -> impl Strategy<Value = String> {
    prop::collection::vec(any::<char>(), 0..32)
        .prop_map(|characters| characters.into_iter().collect())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn generated_task_snapshots_survive_checkpoint_round_trip(
        descriptions in prop::collection::vec(checkpoint_description(), 0..8),
    ) {
        let workspace = TempWorkspace::new();
        let mut session = TaskSession::new_in_workspace(workspace.0.path()).unwrap();
        for description in descriptions {
            session.create_task(description);
        }
        let expected = session.snapshot();
        let bytes = session.export_checkpoint().unwrap();
        prop_assert!(bytes.len() <= MAX_TASK_SESSION_CHECKPOINT_BYTES);

        let restored = TaskSession::restore_checkpoint_in_workspace(&bytes, workspace.0.path()).unwrap();
        prop_assert_eq!(restored.snapshot(), expected.clone());
        for task in expected.tasks() {
            let before = session.get_task(task.id()).unwrap();
            let after = restored.get_task(task.id()).unwrap();
            prop_assert_eq!(after.description(), before.description());
        }
    }

    #[test]
    fn generated_turn_histories_and_outcomes_survive_checkpoint_restore(
        description in checkpoint_description(),
        outcomes in prop::collection::vec(any::<bool>(), 0..6),
        pending_turn in any::<bool>(),
        terminal_state in 0u8..4,
    ) {
        let workspace = TempWorkspace::new();
        let mut session = TaskSession::new_in_workspace(workspace.0.path()).unwrap();
        let task_id = session.create_task(description).id();
        session
            .get_task_mut(task_id)
            .unwrap()
            .transition(TaskState::Running)
            .unwrap();

        for (index, succeeded) in outcomes.into_iter().enumerate() {
            let task = session.get_task_mut(task_id).unwrap();
            let turn_id = task.create_turn().unwrap();
            task.transition_turn(turn_id, TurnState::Running).unwrap();
            let outcome = if succeeded {
                TurnOutcome::Success {
                    result: format!("generated result {index}"),
                }
            } else {
                TurnOutcome::Failure {
                    detail: format!("generated failure {index}"),
                }
            };
            let activity = [
                TurnActivitySummary::ProcessFinished {
                    succeeded,
                    output_bytes: index,
                },
                if succeeded {
                    TurnActivitySummary::Completed
                } else {
                    TurnActivitySummary::BudgetExhausted { actions: index }
                },
            ];
            session
                .complete_turn_with_activity(task_id, turn_id, outcome, &activity)
                .unwrap();
        }

        if terminal_state == 0 {
            if pending_turn {
                session
                    .get_task_mut(task_id)
                    .unwrap()
                    .create_turn()
                    .unwrap();
            }
        } else {
            let terminal_state = match terminal_state {
                1 => TaskState::Succeeded,
                2 => TaskState::Failed,
                _ => TaskState::Cancelled,
            };
            session
                .get_task_mut(task_id)
                .unwrap()
                .transition(terminal_state)
                .unwrap();
        }

        let expected_snapshot = session.snapshot();
        let expected_task = session.get_task(task_id).unwrap();
        let bytes = session.export_checkpoint().unwrap();
        let restored = TaskSession::restore_checkpoint_in_workspace(&bytes, workspace.0.path()).unwrap();
        let restored_task = restored.get_task(task_id).unwrap();

        prop_assert_eq!(restored.snapshot(), expected_snapshot);
        prop_assert_eq!(restored_task.events(), expected_task.events());
        prop_assert_eq!(restored_task.history(), expected_task.history());
        prop_assert_eq!(restored_task.activity_history(), expected_task.activity_history());
        prop_assert_eq!(restored_task.turns().len(), expected_task.turns().len());
        for (before, after) in expected_task.turns().iter().zip(restored_task.turns()) {
            prop_assert_eq!(after.id(), before.id());
            prop_assert_eq!(after.state(), before.state());
            prop_assert_eq!(after.outcome(), before.outcome());
            prop_assert_eq!(after.events(), before.events());
            prop_assert_eq!(after.activity_history(), before.activity_history());
        }

        let mut document: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        document["tasks"][0]["history"][0]["sequence"] = serde_json::json!(0);
        let corrupted = serde_json::to_vec(&document).unwrap();
        prop_assert_eq!(
            TaskSession::restore_checkpoint_in_workspace(&corrupted, workspace.0.path()).unwrap_err(),
            TaskSessionCheckpointError::InvalidCheckpoint,
        );
    }

    #[test]
    fn arbitrary_bounded_checkpoint_bytes_fail_closed_or_reexport_validly(
        bytes in prop::collection::vec(any::<u8>(), 0..4096),
    ) {
        let workspace = TempWorkspace::new();
        if let Ok(restored) = TaskSession::restore_checkpoint_in_workspace(&bytes, workspace.0.path()) {
            let expected = restored.snapshot();
            let canonical = restored.export_checkpoint().unwrap();
            let round_trip =
                TaskSession::restore_checkpoint_in_workspace(&canonical, workspace.0.path()).unwrap();
            prop_assert_eq!(round_trip.snapshot(), expected);
        }
    }

    #[test]
    fn restore_rejects_generated_duplicate_task_identifiers(task_count in 2usize..8) {
        let workspace = TempWorkspace::new();
        let mut session = TaskSession::new_in_workspace(workspace.0.path()).unwrap();
        for index in 0..task_count {
            session.create_task(format!("generated task {index}"));
        }
        let bytes = session.export_checkpoint().unwrap();
        let mut document: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let tasks = document["tasks"].as_array_mut().unwrap();
        let first_id = tasks[0]["id"].clone();
        tasks[1]["id"] = first_id;
        let corrupted = serde_json::to_vec(&document).unwrap();

        let result = TaskSession::restore_checkpoint_in_workspace(&corrupted, workspace.0.path());
        prop_assert_eq!(result.unwrap_err(), TaskSessionCheckpointError::InvalidCheckpoint);
    }
}

#[test]
fn checkpoint_restores_version_one_sessions() {
    let mut checkpoint: serde_json::Value =
        serde_json::from_slice(&TaskSession::new().export_checkpoint().unwrap()).unwrap();
    checkpoint["version"] = serde_json::json!(1);
    let bytes = serde_json::to_vec(&checkpoint).unwrap();

    TaskSession::restore_checkpoint(&bytes).expect("restore legacy version 1 checkpoint");
}

#[test]
fn version_one_process_evidence_requires_fresh_full_suite_verification() {
    let workspace = TempWorkspace::new();
    let mut session = TaskSession::new_in_workspace(workspace.0.path()).unwrap();
    let (task_id, turn_id) = {
        let task = session.create_task("resume legacy test evidence");
        task.transition(TaskState::Running).unwrap();
        let task_id = task.id();
        let turn_id = task.create_turn().unwrap();
        task.transition_turn(turn_id, TurnState::Running).unwrap();
        (task_id, turn_id)
    };
    session
        .complete_turn_with_activity(
            task_id,
            turn_id,
            TurnOutcome::Success {
                result: "continued".to_owned(),
            },
            &[
                TurnActivitySummary::ProcessFinished {
                    succeeded: true,
                    output_bytes: 0,
                },
                TurnActivitySummary::Continued,
            ],
        )
        .unwrap();
    let mut checkpoint: serde_json::Value =
        serde_json::from_slice(&session.export_checkpoint().unwrap()).unwrap();
    checkpoint["version"] = serde_json::json!(1);
    let bytes = serde_json::to_vec(&checkpoint).unwrap();
    let restored =
        TaskSession::restore_checkpoint_in_workspace(&bytes, workspace.0.path()).unwrap();

    assert_eq!(
        crate::harness::execution::task_test_verification(&restored, task_id, None),
        Some(crate::harness::execution::ProcessTestVerificationStatus::Failed)
    );
}

#[test]
fn restored_activity_history_requires_ordered_sequences() {
    let workspace = TempWorkspace::new();
    let mut session = TaskSession::new_in_workspace(workspace.0.path()).unwrap();
    let task = session.create_task("record workspace activity");
    task.transition(TaskState::Running).unwrap();
    let task_id = task.id();
    let turn_id = task.create_turn().unwrap();
    task.transition_turn(turn_id, TurnState::Running).unwrap();
    session
        .complete_turn_with_activity(
            task_id,
            turn_id,
            TurnOutcome::Success {
                result: "done".to_owned(),
            },
            &[TurnActivitySummary::FileCreated { bytes_written: 7 }],
        )
        .unwrap();

    let bytes = session.export_checkpoint().unwrap();
    TaskSession::restore_checkpoint_in_workspace(&bytes, workspace.0.path()).unwrap();

    let mut document: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    document["tasks"][0]["activity_history"][0]["sequence"] = serde_json::json!(2);
    let inconsistent = serde_json::to_vec(&document).unwrap();
    assert_eq!(
        TaskSession::restore_checkpoint_in_workspace(&inconsistent, workspace.0.path())
            .unwrap_err(),
        TaskSessionCheckpointError::InvalidCheckpoint,
    );
}

#[test]
fn checkpoint_export_keeps_wire_bytes_and_exact_size_boundary() {
    let workspace = TempWorkspace::new();
    let _restore = CurrentDirGuard::enter(workspace.0.path());
    let mut session = TaskSession::new();
    session.create_task("");
    let empty_description = session.export_checkpoint().unwrap();
    let mut checkpoint: CheckpointSession = serde_json::from_slice(&empty_description).unwrap();
    assert_eq!(serde_json::to_vec(&checkpoint).unwrap(), empty_description);

    let available = MAX_TASK_SESSION_CHECKPOINT_BYTES - empty_description.len();
    checkpoint.tasks[0].description = "a".repeat(available);
    let reference = serde_json::to_vec(&checkpoint).unwrap();
    assert_eq!(reference.len(), MAX_TASK_SESSION_CHECKPOINT_BYTES);
    let restored =
        TaskSession::restore_checkpoint_in_workspace(&reference, workspace.0.path()).unwrap();
    assert_eq!(restored.export_checkpoint().unwrap(), reference);

    checkpoint.tasks[0].description.push('a');
    assert_eq!(
        serialize_checkpoint(&checkpoint),
        Err(TaskSessionCheckpointError::TooLarge)
    );
}

#[test]
fn checkpoint_export_rejects_metadata_dominated_oversize_output() {
    let workspace = TempWorkspace::new();
    let _restore = CurrentDirGuard::enter(workspace.0.path());
    let mut session = TaskSession::new();
    let task = session.create_task("");
    for _ in 0..8192 {
        task.create_turn().unwrap();
    }
    assert_eq!(checkpoint_text_size(&session), Some(0));
    assert_eq!(
        session.export_checkpoint(),
        Err(TaskSessionCheckpointError::TooLarge)
    );
}
