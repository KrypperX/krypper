use krypper::frontend::{
    FrontendHistoryError, FrontendInitError, FrontendProtocol, FrontendSavedTaskError,
    FrontendSnapshotError, FrontendTerminalOutcomeError, FRONTEND_PROTOCOL_VERSION,
    TASK_HISTORY_CAPABILITY, TASK_SNAPSHOT_CAPABILITY, TASK_TERMINAL_OUTCOME_CAPABILITY,
};
use krypper::harness::execution::{self, WorkspaceAction, WorkspaceObservation};
use krypper::streaming::{
    EventSink, StreamEmitter, StreamEnvelope, StreamEvent, TaskHistoryReadError,
    TaskInvocationOutcome, MAX_HISTORY_PAGE_PER_LOG,
};
use krypper::task_lifecycle::{
    TaskSession, TaskState, TurnOutcome, TurnState, MAX_TASK_SESSION_CHECKPOINT_BYTES,
};
use std::convert::Infallible;

#[derive(Default)]
struct HeadlessSink(Vec<StreamEnvelope>);

impl EventSink for HeadlessSink {
    type Error = Infallible;

    fn send(&mut self, envelope: &StreamEnvelope) -> Result<(), Self::Error> {
        self.0.push(envelope.clone());
        Ok(())
    }
}

#[test]
fn version_and_required_capabilities_are_explicit() {
    assert_eq!(
        FrontendProtocol::negotiate(0, &[], &[TASK_HISTORY_CAPABILITY]),
        Err(FrontendInitError::UnsupportedVersion)
    );
    assert_eq!(
        FrontendProtocol::negotiate(
            FRONTEND_PROTOCOL_VERSION,
            &[TASK_HISTORY_CAPABILITY, "krypper.approvals.v1"],
            &[]
        ),
        Err(FrontendInitError::UnsupportedRequiredCapability)
    );
    let protocol =
        FrontendProtocol::negotiate(FRONTEND_PROTOCOL_VERSION, &[TASK_HISTORY_CAPABILITY], &[])
            .unwrap();
    assert_eq!(protocol.version(), FRONTEND_PROTOCOL_VERSION);
    assert!(protocol.supports_task_history());
}

#[test]
fn terminal_outcomes_are_negotiated_and_project_state_without_claiming_saved_pause() {
    let snapshot_only =
        FrontendProtocol::negotiate(FRONTEND_PROTOCOL_VERSION, &[TASK_SNAPSHOT_CAPABILITY], &[])
            .unwrap();
    let terminal = FrontendProtocol::negotiate(
        FRONTEND_PROTOCOL_VERSION,
        &[],
        &[TASK_TERMINAL_OUTCOME_CAPABILITY],
    )
    .unwrap();

    for (state, expected) in [
        (TaskState::Succeeded, TaskInvocationOutcome::Succeeded),
        (TaskState::Failed, TaskInvocationOutcome::Failed),
        (TaskState::Cancelled, TaskInvocationOutcome::Cancelled),
    ] {
        let mut session = TaskSession::new();
        let task = session.create_task("PRIVATE_GOAL");
        let id = task.id();
        task.transition(TaskState::Running).unwrap();
        let turn = task.create_turn().unwrap();
        assert_eq!(
            terminal
                .project_terminal_outcome(&session, id, turn)
                .unwrap(),
            None
        );
        assert_eq!(
            terminal.project_terminal_outcome(&session, id, uuid::Uuid::new_v4()),
            Err(FrontendTerminalOutcomeError::TaskOrTurnNotFound),
        );
        assert_eq!(
            snapshot_only.project_terminal_outcome(&session, id, turn),
            Err(FrontendTerminalOutcomeError::CapabilityNotNegotiated),
        );
        let task = session.get_task_mut(id).unwrap();
        if state == TaskState::Cancelled {
            task.cancel().unwrap();
        } else {
            task.transition_turn(turn, TurnState::Running).unwrap();
            task.complete_turn(
                turn,
                TurnOutcome::Success {
                    result: "PRIVATE_TURN_RESULT".into(),
                },
            )
            .unwrap();
            task.transition(state).unwrap();
        }
        assert_eq!(
            terminal
                .project_terminal_outcome(&session, id, turn)
                .unwrap(),
            Some(StreamEvent::TaskOutcome {
                task_id: id.to_string(),
                turn_id: turn.to_string(),
                outcome: expected
            }),
        );
    }
}

#[test]
fn saved_task_summary_preserves_identifiers_without_exposing_checkpoint_content() {
    let mut session = TaskSession::new();
    let task = session.create_task("PRIVATE_SAVED_TASK_GOAL");
    let task_id = task.id();
    task.transition(TaskState::Running).unwrap();
    task.create_turn().unwrap();
    let bytes = session.export_checkpoint().unwrap();
    let protocol =
        FrontendProtocol::negotiate(FRONTEND_PROTOCOL_VERSION, &[TASK_SNAPSHOT_CAPABILITY], &[])
            .unwrap();
    let summary = protocol.inspect_saved_task(&bytes).unwrap();
    assert_eq!(summary.session_id, session.id());
    assert_eq!(summary.task_id, task_id);
    assert_eq!(summary.state, TaskState::Running);
    assert_eq!(protocol.inspect_saved_task(&bytes).unwrap(), summary);
    assert!(!format!("{summary:?}").contains("PRIVATE_SAVED_TASK_GOAL"));
    assert_eq!(session.export_checkpoint().unwrap(), bytes);
}

#[test]
fn saved_task_summary_rejects_missing_capability_malformed_and_ambiguous_input() {
    let history_only =
        FrontendProtocol::negotiate(FRONTEND_PROTOCOL_VERSION, &[TASK_HISTORY_CAPABILITY], &[])
            .unwrap();
    let protocol =
        FrontendProtocol::negotiate(FRONTEND_PROTOCOL_VERSION, &[TASK_SNAPSHOT_CAPABILITY], &[])
            .unwrap();
    let malformed = b"PRIVATE_MALFORMED_CHECKPOINT";
    assert_eq!(
        history_only.inspect_saved_task(malformed),
        Err(FrontendSavedTaskError::CapabilityNotNegotiated)
    );
    let error = protocol.inspect_saved_task(malformed).unwrap_err();
    assert_eq!(error, FrontendSavedTaskError::InvalidCheckpoint);
    assert!(!error.to_string().contains("PRIVATE_MALFORMED_CHECKPOINT"));
    assert_eq!(
        protocol.inspect_saved_task(&vec![0; MAX_TASK_SESSION_CHECKPOINT_BYTES + 1]),
        Err(FrontendSavedTaskError::InvalidCheckpoint)
    );
    let mut session = TaskSession::new();
    assert_eq!(
        protocol.inspect_saved_task(&session.export_checkpoint().unwrap()),
        Err(FrontendSavedTaskError::ExpectedSingleTask)
    );
    session.create_task("first");
    session.create_task("second");
    assert_eq!(
        protocol.inspect_saved_task(&session.export_checkpoint().unwrap()),
        Err(FrontendSavedTaskError::ExpectedSingleTask)
    );
}

#[test]
fn saved_task_summary_keeps_the_checkpoint_workspace_binding() {
    let workspace = tempfile::tempdir().unwrap();
    let mut session = TaskSession::new_in_workspace(workspace.path()).unwrap();
    session.create_task("PRIVATE_OTHER_WORKSPACE_GOAL");
    let bytes = session.export_checkpoint().unwrap();
    let protocol =
        FrontendProtocol::negotiate(FRONTEND_PROTOCOL_VERSION, &[TASK_SNAPSHOT_CAPABILITY], &[])
            .unwrap();
    assert_eq!(
        protocol.inspect_saved_task(&bytes),
        Err(FrontendSavedTaskError::InvalidCheckpoint)
    );
    assert_eq!(session.export_checkpoint().unwrap(), bytes);
}

#[test]
fn each_frontend_selects_presentation_for_the_same_authorized_task() {
    let mut session = TaskSession::new();
    let task_id = session.create_task("PRIVATE_FRONTEND_TEST_GOAL").id();
    let task = session.get_task_mut(task_id).unwrap();
    task.transition(TaskState::Running).unwrap();
    task.create_turn().unwrap();
    let before = session.export_checkpoint().unwrap();

    // Both test callers already have host read access to this task.
    let viewer = FrontendProtocol::negotiate(
        FRONTEND_PROTOCOL_VERSION,
        &[],
        &[TASK_HISTORY_CAPABILITY, "vendor.unknown.v2"],
    )
    .unwrap();
    let minimal =
        FrontendProtocol::negotiate(FRONTEND_PROTOCOL_VERSION, &[], &["krypper.approvals.v1"])
            .unwrap();
    assert!(viewer.supports_task_history());
    assert!(!minimal.supports_task_history());
    assert_eq!(
        minimal
            .prepare_task_history(&session, task_id, None, 1)
            .unwrap_err(),
        FrontendHistoryError::CapabilityNotNegotiated
    );
    assert_eq!(
        viewer
            .prepare_task_history(&session, task_id, None, 0)
            .unwrap_err(),
        FrontendHistoryError::History(TaskHistoryReadError::InvalidLimit)
    );

    let mut sink = StreamEmitter::new(HeadlessSink::default());
    let first = viewer
        .prepare_task_history(&session, task_id, None, 1)
        .unwrap()
        .deliver(&mut sink)
        .unwrap();
    assert!(first.has_more);
    let second = viewer
        .prepare_task_history(&session, task_id, Some(first.acknowledged), 1)
        .unwrap()
        .deliver(&mut sink)
        .unwrap();
    assert!(!second.has_more);
    let view = sink.into_inner().0;
    assert_eq!(view.len(), 2);
    for (index, envelope) in view.iter().enumerate() {
        assert!(matches!(
            &envelope.event,
            StreamEvent::TaskLifecycleChanged { task_id: id, history_position, .. }
                if id == &task_id.to_string() && *history_position == index as u64 + 1
        ));
    }
    assert!(!serde_json::to_string(&view)
        .unwrap()
        .contains("PRIVATE_FRONTEND_TEST_GOAL"));

    let restored = TaskSession::restore_checkpoint(&before).unwrap();
    assert_eq!(
        viewer
            .prepare_task_history(&restored, task_id, Some(second.acknowledged), 1)
            .unwrap_err(),
        FrontendHistoryError::History(TaskHistoryReadError::ExpiredCursor)
    );
    assert_eq!(session.export_checkpoint().unwrap(), before);
}

#[test]
fn snapshot_baseline_does_not_enable_history_for_a_snapshot_only_client() {
    let mut session = TaskSession::new();
    let task = session.create_task("PRIVATE_FRONTEND_CAPABILITY_GOAL");
    let task_id = task.id();
    task.transition(TaskState::Running).unwrap();
    task.create_turn().unwrap();
    let snapshot_only =
        FrontendProtocol::negotiate(FRONTEND_PROTOCOL_VERSION, &[TASK_SNAPSHOT_CAPABILITY], &[])
            .unwrap();
    let history_only =
        FrontendProtocol::negotiate(FRONTEND_PROTOCOL_VERSION, &[TASK_HISTORY_CAPABILITY], &[])
            .unwrap();
    let baseline = snapshot_only
        .task_snapshot(&session, task_id)
        .unwrap()
        .history_baseline;

    // The host explicitly permits both clients to read this task. The cursor
    // is a position, not a substitute for negotiating history presentation.
    session
        .get_task_mut(task_id)
        .unwrap()
        .create_turn()
        .unwrap();
    let before = session.export_checkpoint().unwrap();
    assert_eq!(
        snapshot_only
            .prepare_task_history(&session, task_id, Some(baseline), 1)
            .unwrap_err(),
        FrontendHistoryError::CapabilityNotNegotiated
    );
    assert_eq!(
        history_only.task_snapshot(&session, task_id),
        Err(FrontendSnapshotError::CapabilityNotNegotiated)
    );

    let mut sink = StreamEmitter::new(HeadlessSink::default());
    let result = history_only
        .prepare_task_history(&session, task_id, Some(baseline), 1)
        .unwrap()
        .deliver(&mut sink)
        .unwrap();
    assert!(!result.has_more);
    let events = sink.into_inner().0;
    assert_eq!(events.len(), 1);
    assert!(matches!(
        &events[0].event,
        StreamEvent::TaskLifecycleChanged { task_id: id, history_position, .. }
            if id == &task_id.to_string() && *history_position == baseline.lifecycle_position() + 1
    ));
    assert!(!serde_json::to_string(&events)
        .unwrap()
        .contains("PRIVATE_FRONTEND_CAPABILITY_GOAL"));
    assert_eq!(session.export_checkpoint().unwrap(), before);
}

#[test]
fn snapshot_rebases_a_current_view_without_replaying_old_history() {
    fn add_observed_turn(session: &mut TaskSession, task_id: uuid::Uuid) {
        let task = session.get_task_mut(task_id).unwrap();
        let turn = task.create_turn().unwrap();
        task.transition_turn(turn, TurnState::Running).unwrap();
        let mut decision = |_: &str, _: &[WorkspaceObservation]| WorkspaceAction::Complete {
            result: "PRIVATE_FRONTEND_RESULT".into(),
        };
        execution::run_goal_turn_with_budget(
            session,
            task_id,
            turn,
            "observe headless metadata",
            1,
            &mut decision,
        )
        .unwrap();
    }

    let mut session = TaskSession::new();
    let task_id = session.create_task("PRIVATE_FRONTEND_GOAL").id();
    session
        .get_task_mut(task_id)
        .unwrap()
        .transition(TaskState::Running)
        .unwrap();
    add_observed_turn(&mut session, task_id);

    let history_only =
        FrontendProtocol::negotiate(FRONTEND_PROTOCOL_VERSION, &[TASK_HISTORY_CAPABILITY], &[])
            .unwrap();
    assert!(!history_only.supports_task_snapshot());
    assert_eq!(
        history_only.task_snapshot(&session, task_id),
        Err(FrontendSnapshotError::CapabilityNotNegotiated)
    );
    let client = FrontendProtocol::negotiate(
        FRONTEND_PROTOCOL_VERSION,
        &[TASK_SNAPSHOT_CAPABILITY],
        &[TASK_HISTORY_CAPABILITY],
    )
    .unwrap();
    assert!(client.supports_task_snapshot());
    assert_eq!(
        client.task_snapshot(&session, uuid::Uuid::nil()),
        Err(FrontendSnapshotError::TaskNotFound)
    );

    let old = client.task_snapshot(&session, task_id).unwrap();
    assert_eq!(old.state, TaskState::Running);
    assert_eq!(old.task_id, task_id);
    assert_eq!(old.session_id, session.id());
    assert_eq!(old.history_baseline.activity_position(), 1);
    assert!(!format!("{old:?}").contains("PRIVATE_FRONTEND_"));

    add_observed_turn(&mut session, task_id);
    let saved = session.export_checkpoint().unwrap();
    let restored = TaskSession::restore_checkpoint(&saved).unwrap();
    assert_eq!(
        client
            .prepare_task_history(&restored, task_id, Some(old.history_baseline), 1)
            .unwrap_err(),
        FrontendHistoryError::History(TaskHistoryReadError::ExpiredCursor)
    );

    let fresh = client.task_snapshot(&restored, task_id).unwrap();
    assert_eq!(fresh.task_id, old.task_id);
    assert_eq!(fresh.session_id, old.session_id);
    assert_eq!(fresh.history_baseline.activity_position(), 2);
    let mut sink = StreamEmitter::new(HeadlessSink::default());
    let progress = client
        .prepare_task_history(&restored, task_id, Some(fresh.history_baseline), 1)
        .unwrap()
        .deliver(&mut sink)
        .unwrap();
    assert!(!progress.has_more);
    assert!(sink.into_inner().0.is_empty());
    assert_eq!(restored.export_checkpoint().unwrap(), saved);

    // On the live session, the original baseline starts after the first turn
    // and still observes the new lifecycle and activity records separately.
    let mut sink = StreamEmitter::new(HeadlessSink::default());
    let page = client
        .prepare_task_history(&session, task_id, Some(old.history_baseline), 1)
        .unwrap()
        .deliver(&mut sink)
        .unwrap();
    assert!(page.has_more);
    let view = sink.into_inner().0;
    assert_eq!(view.len(), 2);
    assert!(matches!(
        view[0].event,
        StreamEvent::TaskLifecycleChanged { history_position, .. }
            if history_position == old.history_baseline.lifecycle_position() + 1
    ));
    assert!(matches!(
        view[1].event,
        StreamEvent::TaskActivityRecorded {
            activity_position: 2,
            ..
        }
    ));
}

#[test]
fn snapshot_shows_the_latest_created_turn_without_inferring_activity() {
    let client =
        FrontendProtocol::negotiate(FRONTEND_PROTOCOL_VERSION, &[TASK_SNAPSHOT_CAPABILITY], &[])
            .unwrap();
    let mut session = TaskSession::new();
    let task_id = session.create_task("PRIVATE_FRONTEND_GOAL").id();
    assert_eq!(
        client.task_snapshot(&session, task_id).unwrap().latest_turn,
        None
    );

    let task = session.get_task_mut(task_id).unwrap();
    task.transition(TaskState::Running).unwrap();
    let first = task.create_turn().unwrap();
    task.transition_turn(first, TurnState::Running).unwrap();
    let second = task.create_turn().unwrap();

    let view = client.task_snapshot(&session, task_id).unwrap();
    assert_eq!(view.state, TaskState::Running);
    let turn = view.latest_turn.unwrap();
    assert_eq!(turn.id(), second);
    assert_eq!(turn.state(), TurnState::Pending);
    assert!(!format!("{view:?}").contains("PRIVATE_FRONTEND_GOAL"));

    session.get_task_mut(task_id).unwrap().cancel().unwrap();
    let restored = TaskSession::restore_checkpoint(&session.export_checkpoint().unwrap()).unwrap();
    let view = client.task_snapshot(&restored, task_id).unwrap();
    let turn = view.latest_turn.unwrap();
    assert_eq!(view.state, TaskState::Cancelled);
    assert_eq!(turn.id(), second);
    assert_eq!(turn.state(), TurnState::Cancelled);
}

#[test]
fn snapshot_distinguishes_verified_task_outcomes_after_identically_completed_turns() {
    use krypper::harness::verification::{
        reconcile_task_state_with_checks, CompletionCheckEvidence, CompletionCheckEvidenceStatus,
        CompletionEvidenceSource, RequiredCompletionCheck,
    };

    let viewer =
        FrontendProtocol::negotiate(FRONTEND_PROTOCOL_VERSION, &[TASK_SNAPSHOT_CAPABILITY], &[])
            .unwrap();
    for (status, expected_state) in [
        (CompletionCheckEvidenceStatus::Passed, TaskState::Succeeded),
        (CompletionCheckEvidenceStatus::Failed, TaskState::Failed),
    ] {
        let mut session = TaskSession::new();
        let task = session.create_task("PRIVATE_HEADLESS_VERIFICATION_GOAL");
        let task_id = task.id();
        task.transition(TaskState::Running).unwrap();
        let turn_id = task.create_turn().unwrap();
        task.transition_turn(turn_id, TurnState::Running).unwrap();
        let mut decide = |_: &str, _: &[WorkspaceObservation]| WorkspaceAction::Complete {
            result: "PRIVATE_HEADLESS_CLAIM".into(),
        };
        let result = execution::run_goal_turn_with_budget(
            &mut session,
            task_id,
            turn_id,
            "completed fixture",
            1,
            &mut decide,
        )
        .unwrap();
        assert_eq!(
            result.stop_reason(),
            execution::GoalTurnStopReason::Completed
        );
        reconcile_task_state_with_checks(
            &mut session,
            task_id,
            result.stop_reason(),
            &[RequiredCompletionCheck {
                id: "fixture_result".into(),
                description: "Independently verify the fixture result".into(),
            }],
            &[CompletionCheckEvidence {
                check_id: "fixture_result".into(),
                status,
                source: CompletionEvidenceSource::DeterministicLocalCheck,
                summary: "Fixture evidence recorded by the host".into(),
            }],
        )
        .unwrap();
        let checkpoint = session.export_checkpoint().unwrap();
        let restored = TaskSession::restore_checkpoint(&checkpoint).unwrap();
        let before_read = restored.export_checkpoint().unwrap();
        let snapshot = viewer.task_snapshot(&restored, task_id).unwrap();
        assert_eq!(snapshot.task_id, task_id);
        assert_eq!(snapshot.state, expected_state);
        let latest = snapshot.latest_turn.unwrap();
        assert_eq!(latest.id(), turn_id);
        assert_eq!(latest.state(), TurnState::Succeeded);
        assert!(!format!("{snapshot:?}").contains("PRIVATE_HEADLESS_"));
        assert_eq!(restored.export_checkpoint().unwrap(), before_read);
    }
}

#[test]
fn snapshot_counts_each_pending_and_running_turn_without_inferring_worker_liveness() {
    use krypper::task_lifecycle::TurnOutcome;

    let viewer =
        FrontendProtocol::negotiate(FRONTEND_PROTOCOL_VERSION, &[TASK_SNAPSHOT_CAPABILITY], &[])
            .unwrap();
    let mut session = TaskSession::new();
    let task = session.create_task("PRIVATE_FRONTEND_TURN_COUNTS");
    let id = task.id();
    let before = session.export_checkpoint().unwrap();
    let empty = viewer.task_snapshot(&session, id).unwrap();
    assert_eq!((empty.pending_turn_count, empty.running_turn_count), (0, 0));
    assert_eq!(session.export_checkpoint().unwrap(), before);

    let task = session.get_task_mut(id).unwrap();
    task.transition(TaskState::Running).unwrap();
    let first = task.create_turn().unwrap();
    let second = task.create_turn().unwrap();
    task.transition_turn(first, TurnState::Running).unwrap();
    task.transition_turn(second, TurnState::Running).unwrap();
    task.create_turn().unwrap();
    let newest = task.create_turn().unwrap();

    let live = viewer.task_snapshot(&session, id).unwrap();
    assert_eq!(live.latest_turn.unwrap().id(), newest);
    assert_eq!(live.latest_turn.unwrap().state(), TurnState::Pending);
    assert_eq!((live.pending_turn_count, live.running_turn_count), (2, 2));

    session
        .complete_turn(
            id,
            first,
            TurnOutcome::Success {
                result: "PRIVATE_TURN_RESULT".into(),
            },
        )
        .unwrap();
    let after_one = viewer.task_snapshot(&session, id).unwrap();
    assert_eq!(
        (after_one.pending_turn_count, after_one.running_turn_count),
        (2, 1)
    );
    assert_eq!(after_one.state, TaskState::Running);
    assert!(
        after_one.history_baseline.lifecycle_position()
            > live.history_baseline.lifecycle_position()
    );

    session.get_task_mut(id).unwrap().cancel().unwrap();
    let checkpoint = session.export_checkpoint().unwrap();
    let restored = TaskSession::restore_checkpoint(&checkpoint).unwrap();
    let stopped = viewer.task_snapshot(&restored, id).unwrap();
    assert_eq!(
        (stopped.pending_turn_count, stopped.running_turn_count),
        (0, 0)
    );
    assert_eq!(stopped.state, TaskState::Cancelled);
    assert_eq!(stopped.latest_turn.unwrap().id(), newest);
    assert_eq!(stopped.latest_turn.unwrap().state(), TurnState::Cancelled);
    assert!(!format!("{stopped:?}").contains("PRIVATE_"));
    assert_eq!(restored.export_checkpoint().unwrap(), checkpoint);
}

#[test]
fn frontend_errors_expose_safe_text_and_keep_typed_causes() {
    use std::error::Error;

    let unsupported =
        FrontendProtocol::negotiate(FRONTEND_PROTOCOL_VERSION, &["PRIVATE_CAPABILITY_NAME"], &[])
            .unwrap_err();
    assert_eq!(
        unsupported.to_string(),
        "unsupported required frontend capability"
    );

    let client = FrontendProtocol::negotiate(
        FRONTEND_PROTOCOL_VERSION,
        &[TASK_HISTORY_CAPABILITY, TASK_SNAPSHOT_CAPABILITY],
        &[],
    )
    .unwrap();
    let mut original = TaskSession::new();
    let id = original.create_task("Synthetic frontend task").id();
    let snapshot = client.task_snapshot(&original, id).unwrap();
    let checkpoint = original.export_checkpoint().unwrap();
    let restored = TaskSession::restore_checkpoint(&checkpoint).unwrap();

    let history = client
        .prepare_task_history(&restored, id, Some(snapshot.history_baseline), 1)
        .unwrap_err();
    let boxed: Box<dyn Error> = history.into();
    assert!(boxed.to_string().contains("history cursor"));
    assert_eq!(
        boxed
            .source()
            .and_then(|source| source.downcast_ref::<TaskHistoryReadError>()),
        Some(&TaskHistoryReadError::ExpiredCursor)
    );

    let unrelated = TaskSession::new();
    let missing = client.task_snapshot(&unrelated, id).unwrap_err();
    assert_eq!(missing, FrontendSnapshotError::TaskNotFound);
    assert_eq!(missing.to_string(), "task does not exist in this session");
    assert_eq!(
        client
            .prepare_task_history(&unrelated, id, None, 1)
            .unwrap_err(),
        FrontendHistoryError::History(TaskHistoryReadError::TaskNotFound)
    );
}

#[test]
fn invalid_history_page_limits_leave_the_start_cursor_reusable() {
    let viewer = FrontendProtocol::negotiate(
        FRONTEND_PROTOCOL_VERSION,
        &[TASK_HISTORY_CAPABILITY, TASK_SNAPSHOT_CAPABILITY],
        &[],
    )
    .unwrap();
    let mut session = TaskSession::new();
    let task_id = session.create_task("Synthetic page limit fixture").id();
    let before = viewer.task_snapshot(&session, task_id).unwrap();

    let task = session.get_task_mut(task_id).unwrap();
    task.create_turn().unwrap();
    task.create_turn().unwrap();
    let after = viewer.task_snapshot(&session, task_id).unwrap();
    let checkpoint = session.export_checkpoint().unwrap();

    for invalid in [0, MAX_HISTORY_PAGE_PER_LOG + 1] {
        assert_eq!(
            viewer
                .prepare_task_history(&session, task_id, Some(before.history_baseline), invalid)
                .unwrap_err(),
            FrontendHistoryError::History(TaskHistoryReadError::InvalidLimit)
        );
    }

    let mut sink = StreamEmitter::new(HeadlessSink::default());
    let first = viewer
        .prepare_task_history(&session, task_id, Some(before.history_baseline), 1)
        .unwrap()
        .deliver(&mut sink)
        .unwrap();
    assert!(first.has_more);
    assert_eq!(
        first.acknowledged.lifecycle_position(),
        before.history_baseline.lifecycle_position() + 1
    );
    let second = viewer
        .prepare_task_history(
            &session,
            task_id,
            Some(first.acknowledged),
            MAX_HISTORY_PAGE_PER_LOG,
        )
        .unwrap()
        .deliver(&mut sink)
        .unwrap();
    assert!(!second.has_more);
    assert_eq!(second.acknowledged, after.history_baseline);
    let records = sink.into_inner().0;
    assert_eq!(records.len(), 2);
    for (index, record) in records.iter().enumerate() {
        assert!(matches!(
            record.event,
            StreamEvent::TaskLifecycleChanged { history_position, .. }
                if history_position == before.history_baseline.lifecycle_position()
                    + 1 + index as u64
        ));
    }
    assert_eq!(session.export_checkpoint().unwrap(), checkpoint);
}

#[test]
fn switching_tasks_never_reuses_the_previous_snapshot_cursor() {
    // The host has authorized both reads. The fixture tests cursor scoping, not access control.
    let client = FrontendProtocol::negotiate(
        FRONTEND_PROTOCOL_VERSION,
        &[TASK_SNAPSHOT_CAPABILITY, TASK_HISTORY_CAPABILITY],
        &[],
    )
    .unwrap();
    let mut session = TaskSession::new();
    let first = session.create_task("PRIVATE_FIRST_FRONTEND_GOAL").id();
    let next = session.create_task("PRIVATE_NEXT_FRONTEND_GOAL").id();
    for id in [first, next] {
        session
            .get_task_mut(id)
            .unwrap()
            .transition(TaskState::Running)
            .unwrap();
    }
    let first_view = client.task_snapshot(&session, first).unwrap();
    let next_view = client.task_snapshot(&session, next).unwrap();
    assert_eq!(first_view.session_id, next_view.session_id);
    assert_eq!(
        first_view.history_baseline.lifecycle_position(),
        next_view.history_baseline.lifecycle_position()
    );

    session
        .get_task_mut(next)
        .unwrap()
        .transition(TaskState::Succeeded)
        .unwrap();
    let before = session.export_checkpoint().unwrap();
    assert_eq!(
        client
            .prepare_task_history(&session, next, Some(first_view.history_baseline), 1)
            .unwrap_err(),
        FrontendHistoryError::History(TaskHistoryReadError::CursorForDifferentTask)
    );

    let mut sink = StreamEmitter::new(HeadlessSink::default());
    let page = client
        .prepare_task_history(&session, next, Some(next_view.history_baseline), 1)
        .unwrap()
        .deliver(&mut sink)
        .unwrap();
    assert!(!page.has_more);
    let records = sink.into_inner().0;
    assert_eq!(records.len(), 1);
    assert!(matches!(
        &records[0].event,
        StreamEvent::TaskLifecycleChanged { task_id, history_position, .. }
            if task_id == &next.to_string()
                && *history_position == next_view.history_baseline.lifecycle_position() + 1
    ));
    assert_eq!(
        client.task_snapshot(&session, next).unwrap().state,
        TaskState::Succeeded
    );
    assert_eq!(
        client.task_snapshot(&session, first).unwrap().state,
        TaskState::Running
    );
    assert!(!serde_json::to_string(&records)
        .unwrap()
        .contains("PRIVATE_"));
    assert_eq!(session.export_checkpoint().unwrap(), before);
}

#[test]
fn bounded_current_view_rebases_a_live_backlog_without_acknowledging_it() {
    let client = FrontendProtocol::negotiate(
        FRONTEND_PROTOCOL_VERSION,
        &[TASK_SNAPSHOT_CAPABILITY, TASK_HISTORY_CAPABILITY],
        &[],
    )
    .unwrap();
    let mut session = TaskSession::new();
    let task = session.create_task("PRIVATE_HEADLESS_BACKLOG_GOAL");
    let task_id = task.id();
    task.transition(TaskState::Running).unwrap();
    let old = client.task_snapshot(&session, task_id).unwrap();

    // The host advances the task while the read-only viewer is behind.
    let task = session.get_task_mut(task_id).unwrap();
    task.create_turn().unwrap();
    let newest = task.create_turn().unwrap();
    let before_rebase = session.export_checkpoint().unwrap();

    // This current-state viewer allocates only a single page, then stops
    // deriving a view from deltas if additional backlog remains.
    let mut sink = StreamEmitter::new(HeadlessSink::default());
    let partial = client
        .prepare_task_history(&session, task_id, Some(old.history_baseline), 1)
        .unwrap()
        .deliver(&mut sink)
        .unwrap();
    assert!(partial.has_more);
    assert_eq!(sink.into_inner().0.len(), 1);

    let fresh = client.task_snapshot(&session, task_id).unwrap();
    assert_eq!(fresh.latest_turn.unwrap().id(), newest);
    assert_eq!(
        fresh.history_baseline.lifecycle_position(),
        partial.acknowledged.lifecycle_position() + 1
    );
    assert_eq!(session.export_checkpoint().unwrap(), before_rebase);

    // The skipped record remains independently readable; a snapshot cursor
    // describes a current view, not consumption of older history.
    let mut backlog_sink = StreamEmitter::new(HeadlessSink::default());
    let backlog = client
        .prepare_task_history(&session, task_id, Some(partial.acknowledged), 1)
        .unwrap()
        .deliver(&mut backlog_sink)
        .unwrap();
    assert!(!backlog.has_more);
    assert_eq!(backlog_sink.into_inner().0.len(), 1);
    assert_eq!(backlog.acknowledged, fresh.history_baseline);

    let later = session
        .get_task_mut(task_id)
        .unwrap()
        .create_turn()
        .unwrap();
    let before_follow = session.export_checkpoint().unwrap();
    let mut follow_sink = StreamEmitter::new(HeadlessSink::default());
    let follow = client
        .prepare_task_history(&session, task_id, Some(fresh.history_baseline), 1)
        .unwrap()
        .deliver(&mut follow_sink)
        .unwrap();
    let records = follow_sink.into_inner().0;
    assert!(!follow.has_more);
    assert_eq!(records.len(), 1);
    assert!(matches!(
        records[0].event,
        StreamEvent::TaskLifecycleChanged { history_position, .. }
            if history_position == fresh.history_baseline.lifecycle_position() + 1
    ));
    assert!(!serde_json::to_string(&records)
        .unwrap()
        .contains("PRIVATE_"));
    assert_eq!(
        client
            .task_snapshot(&session, task_id)
            .unwrap()
            .latest_turn
            .unwrap()
            .id(),
        later
    );
    assert_eq!(session.export_checkpoint().unwrap(), before_follow);
}

#[test]
fn prepared_history_page_leaves_later_host_cancellation_for_a_later_bounded_page() {
    use krypper::streaming::TaskLifecycleTransition;

    let viewer = FrontendProtocol::negotiate(
        FRONTEND_PROTOCOL_VERSION,
        &[TASK_SNAPSHOT_CAPABILITY, TASK_HISTORY_CAPABILITY],
        &[],
    )
    .unwrap();
    let mut session = TaskSession::new();
    let task = session.create_task("PRIVATE_HEADLESS_POLL_GOAL");
    let task_id = task.id();
    task.transition(TaskState::Running).unwrap();
    let baseline = viewer.task_snapshot(&session, task_id).unwrap();

    session
        .get_task_mut(task_id)
        .unwrap()
        .create_turn()
        .unwrap();
    let prepared_end = viewer.task_snapshot(&session, task_id).unwrap();
    let page = viewer
        .prepare_task_history(&session, task_id, Some(baseline.history_baseline), 1)
        .unwrap();

    // The host changes state after the viewer has prepared its page, but
    // before the sink receives it. has_more only describes that earlier read.
    let task = session.get_task_mut(task_id).unwrap();
    task.create_turn().unwrap();
    task.cancel().unwrap();
    let after_cancel = session.export_checkpoint().unwrap();
    let cancelled = viewer.task_snapshot(&session, task_id).unwrap();
    assert_eq!(cancelled.state, TaskState::Cancelled);

    let mut sink = StreamEmitter::new(HeadlessSink::default());
    let first = page.deliver(&mut sink).unwrap();
    assert!(!first.has_more);
    assert_eq!(first.acknowledged, prepared_end.history_baseline);
    let first_records = sink.into_inner().0;
    assert_eq!(first_records.len(), 1);
    assert!(matches!(
        first_records[0].event,
        StreamEvent::TaskLifecycleChanged { history_position, .. }
            if history_position == baseline.history_baseline.lifecycle_position() + 1
    ));

    let unread =
        cancelled.history_baseline.lifecycle_position() - first.acknowledged.lifecycle_position();
    assert!(unread > 1, "fixture must require multiple one-record pages");
    let mut cursor = first.acknowledged;
    let mut records = Vec::new();
    for index in 0..unread {
        let mut sink = StreamEmitter::new(HeadlessSink::default());
        let page = viewer
            .prepare_task_history(&session, task_id, Some(cursor), 1)
            .unwrap()
            .deliver(&mut sink)
            .unwrap();
        assert_eq!(page.has_more, index + 1 < unread);
        assert_eq!(
            page.acknowledged.lifecycle_position(),
            cursor.lifecycle_position() + 1
        );
        assert_eq!(
            page.acknowledged.activity_position(),
            cursor.activity_position()
        );
        cursor = page.acknowledged;
        let page_records = sink.into_inner().0;
        assert_eq!(page_records.len(), 1);
        assert!(matches!(
            page_records[0].event,
            StreamEvent::TaskLifecycleChanged { history_position, .. }
                if history_position == cursor.lifecycle_position()
        ));
        records.extend(page_records);
    }
    assert_eq!(cursor, cancelled.history_baseline);
    assert!(matches!(
        records.last().unwrap().event,
        StreamEvent::TaskLifecycleChanged {
            transition: TaskLifecycleTransition::Task {
                to: TaskState::Cancelled,
                ..
            },
            ..
        }
    ));
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                record.event,
                StreamEvent::TaskLifecycleChanged {
                    transition: TaskLifecycleTransition::Task {
                        to: TaskState::Cancelled,
                        ..
                    },
                    ..
                }
            ))
            .count(),
        1
    );
    assert!(!serde_json::to_string(&records)
        .unwrap()
        .contains("PRIVATE_HEADLESS_POLL_GOAL"));
    assert_eq!(session.export_checkpoint().unwrap(), after_cancel);
}

#[test]
fn jsonl_frontend_reconnects_after_a_partial_record_without_cancelling_the_task() {
    use krypper::streaming::{EmitError, JsonlSink, TaskLifecycleTransition};
    use std::io::{self, Write};

    #[derive(Default)]
    struct DisconnectDuringSecondFrame {
        bytes: Vec<u8>,
        flushed_first: bool,
        wrote_partial: bool,
    }

    impl Write for DisconnectDuringSecondFrame {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.wrote_partial {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            let written = if self.flushed_first {
                self.wrote_partial = true;
                bytes.len() / 2
            } else {
                bytes.len()
            };
            self.bytes.extend_from_slice(&bytes[..written]);
            Ok(written)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushed_first = true;
            Ok(())
        }
    }

    fn parse_complete_lines(bytes: &[u8]) -> Vec<StreamEnvelope> {
        assert_eq!(bytes.last(), Some(&b'\n'));
        bytes[..bytes.len() - 1]
            .split(|byte| *byte == b'\n')
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect()
    }

    let client = FrontendProtocol::negotiate(
        FRONTEND_PROTOCOL_VERSION,
        &[TASK_SNAPSHOT_CAPABILITY, TASK_HISTORY_CAPABILITY],
        &[],
    )
    .unwrap();
    let mut session = TaskSession::new();
    let task = session.create_task("PRIVATE_HEADLESS_RECONNECT_GOAL");
    task.transition(TaskState::Running).unwrap();
    let id = task.id();
    let baseline = client.task_snapshot(&session, id).unwrap();
    let task = session.get_task_mut(id).unwrap();
    task.create_turn().unwrap();
    task.create_turn().unwrap();
    let before_disconnect = session.export_checkpoint().unwrap();

    let mut old = StreamEmitter::new(JsonlSink::new(DisconnectDuringSecondFrame::default()));
    let failure = client
        .prepare_task_history(&session, id, Some(baseline.history_baseline), 8)
        .unwrap()
        .deliver(&mut old)
        .unwrap_err();
    assert!(
        matches!(failure.cause, EmitError::Sink(err) if err.kind() == io::ErrorKind::BrokenPipe)
    );
    assert_eq!(
        failure.acknowledged.lifecycle_position(),
        baseline.history_baseline.lifecycle_position() + 1
    );
    assert_eq!(
        failure.acknowledged.activity_position(),
        baseline.history_baseline.activity_position()
    );
    let bytes = old.into_inner().into_inner().bytes;
    let split = bytes.iter().rposition(|byte| *byte == b'\n').unwrap() + 1;
    let accepted = parse_complete_lines(&bytes[..split]);
    assert_eq!(accepted.len(), 1);
    assert!(split < bytes.len());
    assert!(serde_json::from_slice::<StreamEnvelope>(&bytes[split..]).is_err());
    assert_eq!(
        client.task_snapshot(&session, id).unwrap().state,
        TaskState::Running
    );
    assert_eq!(session.export_checkpoint().unwrap(), before_disconnect);

    // Only the host can cancel. The observer reconnects after that separately
    // authorized transition, using the prefix it actually accepted.
    session.get_task_mut(id).unwrap().cancel().unwrap();
    let before_reconnect = session.export_checkpoint().unwrap();
    let mut new = StreamEmitter::new(JsonlSink::new(Vec::new()));
    let recovered = client
        .prepare_task_history(&session, id, Some(failure.acknowledged), 8)
        .unwrap()
        .deliver(&mut new)
        .unwrap();
    assert!(!recovered.has_more);
    let new_bytes = new.into_inner().into_inner();
    let fresh = parse_complete_lines(&new_bytes);
    assert_eq!(accepted[0].sequence, 1);
    assert_eq!(fresh[0].sequence, 1);

    let mut uninterrupted = StreamEmitter::new(HeadlessSink::default());
    let expected = client
        .prepare_task_history(&session, id, Some(baseline.history_baseline), 8)
        .unwrap()
        .deliver(&mut uninterrupted)
        .unwrap();
    let expected_records = uninterrupted.into_inner().0;
    assert_eq!(recovered, expected);
    assert_eq!(
        accepted
            .iter()
            .chain(&fresh)
            .map(|record| &record.event)
            .collect::<Vec<_>>(),
        expected_records
            .iter()
            .map(|record| &record.event)
            .collect::<Vec<_>>()
    );
    assert!(fresh.iter().any(|record| matches!(
        record.event,
        StreamEvent::TaskLifecycleChanged {
            transition: TaskLifecycleTransition::Task {
                to: TaskState::Cancelled,
                ..
            },
            ..
        }
    )));
    let final_snapshot = client.task_snapshot(&session, id).unwrap();
    assert_eq!(final_snapshot.state, TaskState::Cancelled);
    assert_eq!(final_snapshot.history_baseline, recovered.acknowledged);
    assert!(!String::from_utf8_lossy(&new_bytes).contains("PRIVATE_HEADLESS_RECONNECT_GOAL"));
    assert_eq!(session.export_checkpoint().unwrap(), before_reconnect);
}

#[test]
fn jsonl_frontend_replays_a_complete_frame_after_flush_failure() {
    use krypper::streaming::{EmitError, JsonlSink};
    use std::io::{self, Write};

    #[derive(Default)]
    struct RejectSecondFlush {
        bytes: Vec<u8>,
        flushes: usize,
    }

    impl Write for RejectSecondFlush {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            if self.flushes == 2 {
                Err(io::ErrorKind::BrokenPipe.into())
            } else {
                Ok(())
            }
        }
    }

    let client = FrontendProtocol::negotiate(
        FRONTEND_PROTOCOL_VERSION,
        &[TASK_SNAPSHOT_CAPABILITY, TASK_HISTORY_CAPABILITY],
        &[],
    )
    .unwrap();
    let mut session = TaskSession::new();
    let task = session.create_task("private flush failure fixture");
    task.transition(TaskState::Running).unwrap();
    let id = task.id();
    let before = client.task_snapshot(&session, id).unwrap().history_baseline;
    let task = session.get_task_mut(id).unwrap();
    task.create_turn().unwrap();
    task.create_turn().unwrap();
    let after = client.task_snapshot(&session, id).unwrap().history_baseline;
    let checkpoint = session.export_checkpoint().unwrap();

    let mut old = StreamEmitter::new(JsonlSink::new(RejectSecondFlush::default()));
    let failed = client
        .prepare_task_history(&session, id, Some(before), 8)
        .unwrap()
        .deliver(&mut old)
        .unwrap_err();
    assert!(
        matches!(failed.cause, EmitError::Sink(error) if error.kind() == io::ErrorKind::BrokenPipe)
    );
    assert_eq!(
        failed.acknowledged.lifecycle_position(),
        before.lifecycle_position() + 1
    );
    assert_eq!(
        failed.acknowledged.activity_position(),
        before.activity_position()
    );

    // The complete second frame was observable, but the producer never got
    // a successful flush. The receiver can recognize its replay by history
    // identity even though the new transport starts its sequence at one.
    let bytes = old.into_inner().into_inner().bytes;
    assert_eq!(bytes.last(), Some(&b'\n'));
    let frames: Vec<StreamEnvelope> = std::str::from_utf8(&bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(frames.len(), 2);
    let mut fresh = StreamEmitter::new(HeadlessSink::default());
    let result = client
        .prepare_task_history(&session, id, Some(failed.acknowledged), 8)
        .unwrap()
        .deliver(&mut fresh)
        .unwrap();
    let replay = fresh.into_inner().0;
    assert_eq!(replay.len(), 1);
    assert_eq!(frames[1].event, replay[0].event);
    assert_eq!((frames[1].sequence, replay[0].sequence), (2, 1));
    assert_eq!(result.acknowledged, after);
    assert!(!result.has_more);
    assert_eq!(session.export_checkpoint().unwrap(), checkpoint);
}

#[test]
fn headless_reconnect_rebases_between_distinct_continuations_of_the_same_task() {
    use krypper::streaming::TaskLifecycleTransition;

    let client = FrontendProtocol::negotiate(
        FRONTEND_PROTOCOL_VERSION,
        &[TASK_HISTORY_CAPABILITY, TASK_SNAPSHOT_CAPABILITY],
        &[],
    )
    .unwrap();
    let mut original = TaskSession::new();
    let task = original.create_task("PRIVATE_SIBLING_FRONTEND_GOAL");
    task.transition(TaskState::Running).unwrap();
    let id = task.id();
    let original_turn = task.create_turn().unwrap();
    let checkpoint = original.export_checkpoint().unwrap();
    let mut left = TaskSession::restore_checkpoint(&checkpoint).unwrap();
    let mut right = TaskSession::restore_checkpoint(&checkpoint).unwrap();

    left.get_task_mut(id).unwrap().cancel().unwrap();
    let cancelled = client.task_snapshot(&left, id).unwrap();
    let current = client.task_snapshot(&right, id).unwrap();
    assert_eq!(cancelled.session_id, current.session_id);
    assert_eq!(cancelled.task_id, current.task_id);
    assert_eq!(cancelled.state, TaskState::Cancelled);
    assert_eq!(current.state, TaskState::Running);
    assert_eq!(current.latest_turn.unwrap().id(), original_turn);

    assert_eq!(
        client
            .prepare_task_history(&right, id, Some(cancelled.history_baseline), 1)
            .unwrap_err(),
        FrontendHistoryError::History(TaskHistoryReadError::ExpiredCursor)
    );
    assert_eq!(
        client
            .prepare_task_history(&left, id, Some(current.history_baseline), 1)
            .unwrap_err(),
        FrontendHistoryError::History(TaskHistoryReadError::ExpiredCursor)
    );

    let saved_left = left.export_checkpoint().unwrap();
    let saved_right = right.export_checkpoint().unwrap();
    let mut sink = StreamEmitter::new(HeadlessSink::default());
    let rebased = client
        .prepare_task_history(&right, id, Some(current.history_baseline), 1)
        .unwrap()
        .deliver(&mut sink)
        .unwrap();
    assert_eq!(rebased.acknowledged, current.history_baseline);
    assert!(!rebased.has_more);
    assert!(sink.into_inner().0.is_empty());
    assert_eq!(left.export_checkpoint().unwrap(), saved_left);
    assert_eq!(right.export_checkpoint().unwrap(), saved_right);

    let next_turn = right.get_task_mut(id).unwrap().create_turn().unwrap();
    assert_ne!(next_turn, original_turn);
    let before_follow = right.export_checkpoint().unwrap();
    let mut sink = StreamEmitter::new(HeadlessSink::default());
    let followed = client
        .prepare_task_history(&right, id, Some(rebased.acknowledged), 1)
        .unwrap()
        .deliver(&mut sink)
        .unwrap();
    assert!(!followed.has_more);
    let events = sink.into_inner().0;
    assert_eq!(events.len(), 1);
    assert!(matches!(
        &events[0].event,
        StreamEvent::TaskLifecycleChanged {
            task_id, history_position, transition: TaskLifecycleTransition::TurnCreated { turn_id, state: TurnState::Pending }
        } if task_id == &id.to_string()
            && *history_position == current.history_baseline.lifecycle_position() + 1
            && turn_id == &next_turn.to_string()
    ));
    assert!(!serde_json::to_string(&events)
        .unwrap()
        .contains("PRIVATE_SIBLING_FRONTEND_GOAL"));
    assert_eq!(right.export_checkpoint().unwrap(), before_follow);
}

#[test]
fn headless_scrollback_drains_ten_thousand_records_in_bounded_pages() {
    const RECORDS: usize = 10_000;
    const PAGE_LIMIT: usize = MAX_HISTORY_PAGE_PER_LOG;

    let client = FrontendProtocol::negotiate(
        FRONTEND_PROTOCOL_VERSION,
        &[TASK_HISTORY_CAPABILITY, TASK_SNAPSHOT_CAPABILITY],
        &[],
    )
    .unwrap();
    let mut session = TaskSession::new();
    let task = session.create_task("Synthetic scrollback workload");
    let task_id = task.id();
    let task_key = task_id.to_string();
    task.transition(TaskState::Running).unwrap();
    for _ in 1..RECORDS {
        task.create_turn().unwrap();
    }

    let snapshot = client.task_snapshot(&session, task_id).unwrap();
    assert_eq!(
        snapshot.history_baseline.lifecycle_position(),
        RECORDS as u64
    );
    assert_eq!(snapshot.history_baseline.activity_position(), 0);

    let mut cursor = None;
    let mut seen = 0;
    for _ in 0..RECORDS.div_ceil(PAGE_LIMIT) {
        // A renderer can drain a page at a time, without collecting the
        // entire history or interpreting delivery sequence as a cursor.
        let mut emitter = StreamEmitter::new(HeadlessSink::default());
        let progress = client
            .prepare_task_history(&session, task_id, cursor, PAGE_LIMIT)
            .unwrap()
            .deliver(&mut emitter)
            .unwrap();
        let records = emitter.into_inner().0;
        assert_eq!(records.len(), PAGE_LIMIT.min(RECORDS - seen));
        for record in records {
            seen += 1;
            assert!(matches!(
                record.event,
                StreamEvent::TaskLifecycleChanged { task_id, history_position, .. }
                    if task_id == task_key && history_position == seen as u64
            ));
        }
        assert_eq!(progress.acknowledged.lifecycle_position(), seen as u64);
        assert_eq!(progress.acknowledged.activity_position(), 0);
        assert_eq!(progress.has_more, seen < RECORDS);
        cursor = Some(progress.acknowledged);
    }
    assert_eq!(seen, RECORDS);
    assert_eq!(cursor, Some(snapshot.history_baseline));
    assert_eq!(client.task_snapshot(&session, task_id).unwrap(), snapshot);
}
