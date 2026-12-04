use super::*;
use crate::contracts::goal_turn::{
    BoundedDecisionSource, DecisionSelection, WorkspaceAction, WorkspaceObservation,
};
use crate::task_lifecycle::{
    TaskState, TurnActivityAction, TurnActivitySummary, TurnOutcome, TurnState,
};
use crate::ToolCallId;
use std::collections::VecDeque;
use std::path::PathBuf;
use uuid::Uuid;

fn session_with_history_records() -> (crate::task_lifecycle::TaskSession, Uuid, Uuid) {
    let mut session = crate::task_lifecycle::TaskSession::new();
    let task_id = session.create_task("PRIVATE_GOAL_SENTINEL").id();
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
    session
        .complete_turn_with_activity(
            task_id,
            turn_id,
            TurnOutcome::Success {
                result: "PRIVATE_RESULT_SENTINEL".into(),
            },
            &[
                TurnActivitySummary::FileRead { bytes_read: 37 },
                TurnActivitySummary::ActionFailed {
                    action: TurnActivityAction::ReadFile,
                },
            ],
        )
        .unwrap();
    (session, task_id, turn_id)
}

struct CorrelatedProjectionDecisions {
    selections: VecDeque<DecisionSelection>,
}

impl BoundedDecisionSource for CorrelatedProjectionDecisions {
    fn choose_action(
        &mut self,
        _goal: &str,
        _observations: &[WorkspaceObservation],
    ) -> WorkspaceAction {
        self.selections
            .pop_front()
            .expect("projection selection")
            .action
    }

    fn choose_action_with_metadata(
        &mut self,
        _goal: &str,
        _observations: &[WorkspaceObservation],
        _guidance: Option<&str>,
        _cancellation: Option<&std::sync::atomic::AtomicBool>,
    ) -> DecisionSelection {
        self.selections.pop_front().expect("projection selection")
    }
}

fn session_with_correlated_history_records() -> (
    crate::test_support::TempDir,
    crate::task_lifecycle::TaskSession,
    Uuid,
    Uuid,
) {
    let workspace = crate::test_support::TempDir::with_prefix("correlated-projection-history-");
    let mut session =
        crate::task_lifecycle::TaskSession::new_in_workspace(workspace.path()).unwrap();
    let task_id = session.create_task("PRIVATE_GOAL_SENTINEL").id();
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
    let mut decisions = CorrelatedProjectionDecisions {
        selections: VecDeque::from([
            DecisionSelection {
                action: WorkspaceAction::CreateFile {
                    path: PathBuf::from("PRIVATE_PATH_SENTINEL.txt"),
                    contents: "PRIVATE_ARGUMENT_SENTINEL".to_owned(),
                },
                tool_call_id: Some(ToolCallId::parse("call-create-file").unwrap()),
            },
            DecisionSelection {
                action: WorkspaceAction::Complete {
                    result: "PRIVATE_RESULT_SENTINEL".to_owned(),
                },
                tool_call_id: Some(ToolCallId::parse("call-complete").unwrap()),
            },
        ]),
    };
    crate::harness::execution::run_goal_turn_with_budget(
        &mut session,
        task_id,
        turn_id,
        "PRIVATE_GOAL_SENTINEL",
        2,
        &mut decisions,
    )
    .unwrap();
    (workspace, session, task_id, turn_id)
}

struct FailOnSecondRecord {
    attempts: usize,
    delivered: Vec<StreamEnvelope>,
}

impl EventSink for FailOnSecondRecord {
    type Error = &'static str;

    fn send(&mut self, event: &StreamEnvelope) -> Result<(), Self::Error> {
        self.attempts += 1;
        if self.attempts == 2 {
            return Err("disconnected");
        }
        self.delivered.push(event.clone());
        Ok(())
    }
}

#[test]
fn task_history_page_projects_correlated_records_with_separate_positions_and_redacted_payloads() {
    let (session, task_id, turn_id) = session_with_history_records();
    let before = session.snapshot();
    let page = read_task_history_page(&session, task_id, None, 128).unwrap();
    assert_eq!(page.lifecycle.len(), 4);
    assert_eq!(page.activity.len(), 2);

    let mut emitter = StreamEmitter::new(RecordingSink::default());
    emit_task_history_page(&page, &mut emitter).unwrap();
    let events = emitter.into_inner().0;
    assert_eq!(events.len(), 6);
    assert!(events
        .iter()
        .enumerate()
        .all(|(index, event)| event.version == 1 && event.sequence == index as u64 + 1));

    assert_eq!(
        events[0].event,
        StreamEvent::TaskLifecycleChanged {
            task_id: task_id.to_string(),
            history_position: 1,
            transition: TaskLifecycleTransition::Task {
                from: TaskState::Pending,
                to: TaskState::Running,
            },
        }
    );
    assert_eq!(
        serde_json::to_value(&events[0]).unwrap(),
        serde_json::json!({
            "version": 1,
            "sequence": 1,
            "type": "task_lifecycle_changed",
            "task_id": task_id.to_string(),
            "history_position": 1,
            "transition": {"type": "task", "from": "pending", "to": "running"}
        })
    );
    assert_eq!(
        events[1].event,
        StreamEvent::TaskLifecycleChanged {
            task_id: task_id.to_string(),
            history_position: 2,
            transition: TaskLifecycleTransition::TurnCreated {
                turn_id: turn_id.to_string(),
                state: TurnState::Pending,
            },
        }
    );
    assert_eq!(
        events[4].event,
        StreamEvent::TaskActivityRecorded {
            task_id: task_id.to_string(),
            turn_id: turn_id.to_string(),
            activity_position: 1,
            kind: TaskActivityKind::FileRead,
            tool_call_id: None,
        }
    );
    assert_eq!(
        serde_json::to_value(&events[4]).unwrap(),
        serde_json::json!({
            "version": 1,
            "sequence": 5,
            "type": "task_activity_recorded",
            "task_id": task_id.to_string(),
            "turn_id": turn_id.to_string(),
            "activity_position": 1,
            "kind": "file_read"
        })
    );
    assert_eq!(
        events[5].event,
        StreamEvent::TaskActivityRecorded {
            task_id: task_id.to_string(),
            turn_id: turn_id.to_string(),
            activity_position: 2,
            kind: TaskActivityKind::ActionFailed,
            tool_call_id: None,
        }
    );
    let json = serde_json::to_string(&events).unwrap();
    assert_eq!(
        serde_json::from_str::<Vec<StreamEnvelope>>(&json).unwrap(),
        events
    );
    assert!(!json.contains("PRIVATE_GOAL_SENTINEL"));
    assert!(!json.contains("PRIVATE_RESULT_SENTINEL"));
    assert!(!json.contains("bytes_read"));
    assert_eq!(session.snapshot(), before);
    assert_eq!(page.next.lifecycle_position(), 4);
    assert_eq!(page.next.activity_position(), 2);
}

#[test]
fn task_history_projection_emits_only_the_matching_validated_call_ids() {
    let (_workspace, session, task_id, turn_id) = session_with_correlated_history_records();
    let before = session.snapshot();
    let page = read_task_history_page(&session, task_id, None, 128).unwrap();
    assert_eq!(page.activity.len(), 2);

    let mut emitter = StreamEmitter::new(RecordingSink::default());
    emit_task_history_page(&page, &mut emitter).unwrap();
    let events = emitter.into_inner().0;
    assert!(events
        .iter()
        .enumerate()
        .all(|(index, event)| event.version == 1 && event.sequence == index as u64 + 1));
    assert_eq!(
        events[4].event,
        StreamEvent::TaskActivityRecorded {
            task_id: task_id.to_string(),
            turn_id: turn_id.to_string(),
            activity_position: 1,
            kind: TaskActivityKind::FileCreated,
            tool_call_id: Some("call-create-file".to_owned()),
        }
    );
    assert_eq!(
        events[5].event,
        StreamEvent::TaskActivityRecorded {
            task_id: task_id.to_string(),
            turn_id: turn_id.to_string(),
            activity_position: 2,
            kind: TaskActivityKind::Completed,
            tool_call_id: Some("call-complete".to_owned()),
        }
    );
    assert_eq!(
        serde_json::to_value(&events[4]).unwrap(),
        serde_json::json!({
            "version": 1,
            "sequence": 5,
            "type": "task_activity_recorded",
            "task_id": task_id.to_string(),
            "turn_id": turn_id.to_string(),
            "activity_position": 1,
            "kind": "file_created",
            "tool_call_id": "call-create-file"
        })
    );
    let json = serde_json::to_string(&events).unwrap();
    for sentinel in [
        "PRIVATE_GOAL_SENTINEL",
        "PRIVATE_PATH_SENTINEL",
        "PRIVATE_ARGUMENT_SENTINEL",
        "PRIVATE_RESULT_SENTINEL",
    ] {
        assert!(!json.contains(sentinel), "leaked {sentinel}");
    }
    assert_eq!(session.snapshot(), before);
}

#[test]
fn activity_summaries_expose_the_shared_bounded_category_for_stream_and_cli_consumers() {
    assert_eq!(
        TurnActivitySummary::FileRead { bytes_read: 37 }
            .kind()
            .as_str(),
        "file_read"
    );
    assert_eq!(
        TurnActivitySummary::ActionFailed {
            action: TurnActivityAction::ReadFile,
        }
        .kind()
        .as_str(),
        "action_failed"
    );
}

#[test]
fn partial_task_history_projection_keeps_authoritative_state_and_page_cursor_unchanged() {
    let (_workspace, session, task_id, _) = session_with_correlated_history_records();
    let before = session.snapshot();
    let page = read_task_history_page(&session, task_id, None, 128).unwrap();
    let next = page.next;
    let mut emitter = StreamEmitter::new(FailOnSecondRecord {
        attempts: 0,
        delivered: Vec::new(),
    });

    assert_eq!(
        emit_task_history_page(&page, &mut emitter),
        Err(EmitError::Sink("disconnected"))
    );
    assert_eq!(page.next, next);
    assert_eq!(emitter.next_sequence(), 2);
    assert_eq!(session.snapshot(), before);

    emit_task_history_page(&page, &mut emitter).unwrap();
    assert_eq!(emitter.next_sequence(), 8);
    let sink = emitter.into_inner();
    assert_eq!(sink.delivered.len(), 7);
    assert_eq!(sink.delivered[0].sequence, 1);
    assert!(matches!(
        sink.delivered[0].event,
        StreamEvent::TaskLifecycleChanged {
            history_position: 1,
            ..
        }
    ));
    assert_eq!(
        sink.delivered
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        [1, 2, 3, 4, 5, 6, 7]
    );
    assert!(matches!(
        &sink.delivered[5].event,
        StreamEvent::TaskActivityRecorded {
            activity_position: 1,
            tool_call_id: Some(id),
            ..
        } if id == "call-create-file"
    ));
    assert_eq!(session.snapshot(), before);
}

#[test]
fn activity_projection_reuses_snapshot_positions_without_mutating_session() {
    let (mut session, first, _) = session_with_history_records();
    let second = session.create_task("PRIVATE_SECOND_GOAL").id();
    let before = session.snapshot();
    let positions = snapshot_positions(&session);
    assert_eq!(
        positions,
        [
            ActivityPosition::new(first.to_string(), 4, 2),
            ActivityPosition::new(second.to_string(), 0, 0),
        ]
    );
    for (task, position) in before.tasks().iter().zip(&positions) {
        assert_eq!(
            position.lifecycle_position,
            task.lifecycle_sequence_high_water()
        );
        assert_eq!(
            position.activity_position,
            task.activity_sequence_high_water()
        );
    }
    let mut emitter = StreamEmitter::new(RecordingSink::default());
    emit_activity_positions(&session, &mut emitter).unwrap();
    let events = emitter.into_inner().0;
    assert_eq!(events.len(), positions.len());
    for (index, (event, position)) in events.iter().zip(positions.iter()).enumerate() {
        assert_eq!(event.version, 1);
        assert_eq!(event.sequence, index as u64 + 1);
        assert_eq!(
            event.event,
            StreamEvent::ActivityPositionUpdated {
                task_id: position.task_id.clone(),
                lifecycle_position: position.lifecycle_position,
                activity_position: position.activity_position,
            }
        );
        let serialized = serde_json::to_string(event).unwrap();
        assert!(!serialized.contains("PRIVATE_"));
    }
    assert_eq!(session.snapshot(), before);
}

#[test]
fn activity_projection_stops_on_sink_failure_without_mutating_session() {
    let mut session = crate::task_lifecycle::TaskSession::new();
    session.create_task("private goal");
    let before = session.snapshot();
    let mut emitter = StreamEmitter::new(FailingSink);
    assert_eq!(
        emit_activity_positions(&session, &mut emitter),
        Err(EmitError::Sink("disconnected"))
    );
    assert_eq!(session.snapshot(), before);
}

#[test]
fn unchanged_snapshot_emits_no_duplicate_position_events() {
    let mut session = crate::task_lifecycle::TaskSession::new();
    session.create_task("private");
    let positions = snapshot_positions(&session);
    let mut emitter = StreamEmitter::new(RecordingSink::default());
    emit_changed_activity_positions(&session, &positions, &mut emitter).unwrap();
    assert!(emitter.into_inner().0.is_empty());
}

#[test]
fn new_task_position_is_emitted_even_with_zero_high_water_marks() {
    let mut session = crate::task_lifecycle::TaskSession::new();
    let previous = snapshot_positions(&session);
    session.create_task("private");
    let before = session.snapshot();
    let mut emitter = StreamEmitter::new(RecordingSink::default());
    emit_changed_activity_positions(&session, &previous, &mut emitter).unwrap();
    let events = emitter.into_inner().0;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].sequence, 1);
    assert_eq!(session.snapshot(), before);
    assert!(!serde_json::to_string(&events).unwrap().contains("private"));
}

#[test]
fn changed_projection_failure_does_not_mutate_authoritative_snapshot() {
    let mut session = crate::task_lifecycle::TaskSession::new();
    session.create_task("private");
    let before = session.snapshot();
    let mut emitter = StreamEmitter::new(FailingSink);
    assert_eq!(
        emit_changed_activity_positions(&session, &[], &mut emitter),
        Err(EmitError::Sink("disconnected"))
    );
    assert_eq!(session.snapshot(), before);
}

#[test]
fn live_reconnect_resumes_after_acknowledged_records_without_replaying_actions() {
    use crate::streaming::prepare_live_task_history_page;

    let (workspace, session, task_id, _) = session_with_correlated_history_records();
    let before = session.snapshot();
    let all = prepare_live_task_history_page(&session, task_id, None, 128).unwrap();
    let mut first = StreamEmitter::new(FailOnSecondRecord {
        attempts: 0,
        delivered: Vec::new(),
    });
    let interrupted = all.deliver(&mut first).unwrap_err();
    assert_eq!(interrupted.cause, EmitError::Sink("disconnected"));
    assert_eq!(interrupted.acknowledged.lifecycle_position(), 1);
    assert_eq!(interrupted.acknowledged.activity_position(), 0);

    // A new transport restarts its delivery sequence, but not history.
    let mut reconnected = StreamEmitter::new(RecordingSink::default());
    let progress =
        prepare_live_task_history_page(&session, task_id, Some(interrupted.acknowledged), 1)
            .unwrap()
            .deliver(&mut reconnected)
            .unwrap();
    assert!(progress.has_more);
    assert_eq!(progress.acknowledged.lifecycle_position(), 2);
    assert_eq!(progress.acknowledged.activity_position(), 1);
    let second = reconnected.into_inner();
    assert_eq!(second.0[0].sequence, 1);
    assert!(matches!(
        second.0[0].event,
        StreamEvent::TaskLifecycleChanged {
            history_position: 2,
            ..
        }
    ));
    assert!(matches!(
        &second.0[1].event,
        StreamEvent::TaskActivityRecorded { activity_position: 1, tool_call_id: Some(id), .. }
            if id == "call-create-file"
    ));

    let mut tail = StreamEmitter::new(RecordingSink::default());
    let exhausted =
        prepare_live_task_history_page(&session, task_id, Some(progress.acknowledged), 128)
            .unwrap()
            .deliver(&mut tail)
            .unwrap();
    assert!(!exhausted.has_more);
    let original = read_task_history_page(&session, task_id, None, 128).unwrap();
    assert_eq!(exhausted.acknowledged, original.next);
    assert!(tail
        .into_inner()
        .0
        .iter()
        .all(|envelope| match envelope.event {
            StreamEvent::TaskLifecycleChanged {
                history_position, ..
            } => history_position > 2,
            StreamEvent::TaskActivityRecorded {
                activity_position, ..
            } => activity_position > 1,
            _ => false,
        }));
    assert_eq!(session.snapshot(), before);
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("PRIVATE_PATH_SENTINEL.txt")).unwrap(),
        "PRIVATE_ARGUMENT_SENTINEL"
    );
}

#[test]
fn live_reconnect_reads_new_records_after_a_prepared_page_and_rejects_foreign_epochs() {
    use crate::streaming::{prepare_live_task_history_page, TaskHistoryReadError};

    let mut session = crate::task_lifecycle::TaskSession::new();
    let task_id = session.create_task("not part of the stream").id();
    session
        .get_task_mut(task_id)
        .unwrap()
        .transition(TaskState::Running)
        .unwrap();
    let prepared = prepare_live_task_history_page(&session, task_id, None, 128).unwrap();
    // Preparing a page does not keep the live session borrowed during delivery.
    let turn_id = session
        .get_task_mut(task_id)
        .unwrap()
        .create_turn()
        .unwrap();

    let mut first = StreamEmitter::new(RecordingSink::default());
    let progress = prepared.deliver(&mut first).unwrap();
    assert!(!progress.has_more);
    assert_eq!(progress.acknowledged.lifecycle_position(), 1);

    let mut reconnected = StreamEmitter::new(RecordingSink::default());
    let read = prepare_live_task_history_page(&session, task_id, Some(progress.acknowledged), 128)
        .unwrap()
        .deliver(&mut reconnected)
        .unwrap();
    assert_eq!(read.acknowledged.lifecycle_position(), 2);
    let events = reconnected.into_inner().0;
    assert_eq!(events.len(), 1);
    assert!(matches!(
        &events[0].event,
        StreamEvent::TaskLifecycleChanged {
            history_position: 2,
            transition: TaskLifecycleTransition::TurnCreated { turn_id: actual, .. },
            ..
        } if actual == &turn_id.to_string()
    ));

    let checkpoint = session.export_checkpoint().unwrap();
    let restored = crate::task_lifecycle::TaskSession::restore_checkpoint(&checkpoint).unwrap();
    assert_eq!(
        prepare_live_task_history_page(&restored, task_id, Some(read.acknowledged), 128)
            .unwrap_err(),
        TaskHistoryReadError::ExpiredCursor
    );

    let other_id = session.create_task("different task").id();
    assert_eq!(
        prepare_live_task_history_page(&session, other_id, Some(read.acknowledged), 128)
            .unwrap_err(),
        TaskHistoryReadError::CursorForDifferentTask
    );
}

#[test]
fn live_reconnect_preserves_the_other_log_position_on_activity_failure() {
    use crate::streaming::prepare_live_task_history_page;

    let (session, task_id, _) = session_with_history_records();
    let mut first = StreamEmitter::new(FailOnSecondRecord {
        attempts: 0,
        delivered: Vec::new(),
    });
    let failed = prepare_live_task_history_page(&session, task_id, None, 1)
        .unwrap()
        .deliver(&mut first)
        .unwrap_err();
    assert_eq!(failed.acknowledged.lifecycle_position(), 1);
    assert_eq!(failed.acknowledged.activity_position(), 0);

    let mut second = StreamEmitter::new(RecordingSink::default());
    let next = prepare_live_task_history_page(&session, task_id, Some(failed.acknowledged), 1)
        .unwrap()
        .deliver(&mut second)
        .unwrap();
    let events = second.into_inner().0;
    assert_eq!(events.len(), 2);
    assert!(matches!(
        events[1].event,
        StreamEvent::TaskActivityRecorded {
            activity_position: 1,
            ..
        }
    ));
    assert_eq!(next.acknowledged.lifecycle_position(), 2);
    assert_eq!(next.acknowledged.activity_position(), 1);
}

#[test]
fn headless_clients_reconcile_lost_history_acknowledgement_without_replaying_effects() {
    use crate::streaming::prepare_live_task_history_page;
    use std::collections::BTreeMap;

    struct LoseActivityAck(Vec<StreamEnvelope>);

    impl EventSink for LoseActivityAck {
        type Error = &'static str;

        fn send(&mut self, envelope: &StreamEnvelope) -> Result<(), Self::Error> {
            self.0.push(envelope.clone());
            if matches!(envelope.event, StreamEvent::TaskActivityRecorded { .. }) {
                return Err("activity received but not acknowledged");
            }
            Ok(())
        }
    }

    fn history_key(envelope: &StreamEnvelope) -> (&str, bool, u64) {
        match &envelope.event {
            StreamEvent::TaskLifecycleChanged {
                task_id,
                history_position,
                ..
            } => (task_id, false, *history_position),
            StreamEvent::TaskActivityRecorded {
                task_id,
                activity_position,
                ..
            } => (task_id, true, *activity_position),
            other => panic!("unexpected history record: {other:?}"),
        }
    }

    let (workspace, session, task_id, _) = session_with_correlated_history_records();
    let before = session.export_checkpoint().unwrap();
    let mut first = StreamEmitter::new(LoseActivityAck(Vec::new()));
    let interrupted = prepare_live_task_history_page(&session, task_id, None, 1)
        .unwrap()
        .deliver(&mut first)
        .unwrap_err();
    assert_eq!(
        interrupted.cause,
        EmitError::Sink("activity received but not acknowledged")
    );
    assert_eq!(interrupted.acknowledged.lifecycle_position(), 1);
    assert_eq!(interrupted.acknowledged.activity_position(), 0);
    let initial = first.into_inner().0;
    assert_eq!(initial.len(), 2);
    assert_ne!(history_key(&initial[0]), history_key(&initial[1]));

    let mut clean = StreamEmitter::new(RecordingSink::default());
    let expected = prepare_live_task_history_page(&session, task_id, None, 128)
        .unwrap()
        .deliver(&mut clean)
        .unwrap();
    assert!(!expected.has_more);

    let mut reconnect = StreamEmitter::new(RecordingSink::default());
    let mut cursor = interrupted.acknowledged;
    for _ in 0..2 {
        let progress = prepare_live_task_history_page(&session, task_id, Some(cursor), 1)
            .unwrap()
            .deliver(&mut reconnect)
            .unwrap();
        assert!(progress.has_more);
        cursor = progress.acknowledged;
    }
    let final_page = prepare_live_task_history_page(&session, task_id, Some(cursor), 128)
        .unwrap()
        .deliver(&mut reconnect)
        .unwrap();
    assert_eq!(final_page, expected);
    let resumed = reconnect.into_inner().0;

    // Transport sequences restart. Only the unacknowledged activity should repeat.
    assert_eq!(resumed[0].sequence, initial[0].sequence);
    assert_ne!(resumed[0].event, initial[0].event);
    assert_eq!(resumed[1].event, initial[1].event);
    let mut combined = BTreeMap::new();
    let mut repeats = 0;
    for envelope in initial.iter().chain(&resumed) {
        if let Some(previous) = combined.insert(history_key(envelope), &envelope.event) {
            assert_eq!(previous, &envelope.event);
            repeats += 1;
        }
    }
    let clean = clean.into_inner().0;
    let clean_view = clean
        .iter()
        .map(|record| (history_key(record), &record.event))
        .collect();
    assert_eq!(repeats, 1);
    assert_eq!(combined, clean_view);
    let json = serde_json::to_string(&resumed).unwrap();
    assert!(!json.contains("PRIVATE_"));
    assert_eq!(session.export_checkpoint().unwrap(), before);
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("PRIVATE_PATH_SENTINEL.txt")).unwrap(),
        "PRIVATE_ARGUMENT_SENTINEL"
    );
}
