use krypper::frontend::{
    FrontendHistoryError, FrontendInitError, FrontendProtocol, FrontendSnapshotError,
    FRONTEND_PROTOCOL_VERSION, TASK_HISTORY_CAPABILITY, TASK_SNAPSHOT_CAPABILITY,
};
use krypper::harness::execution::{self, WorkspaceAction, WorkspaceObservation};
use krypper::streaming::{
    EventSink, StreamEmitter, StreamEnvelope, StreamEvent, TaskHistoryReadError,
};
use krypper::task_lifecycle::{TaskSession, TaskState, TurnState};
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
fn frontend_errors_expose_safe_text_and_keep_typed_causes() {
    use std::error::Error;

    let unsupported =
        FrontendProtocol::negotiate(FRONTEND_PROTOCOL_VERSION, &["PRIVATE_CAPABILITY_NAME"], &[])
            .unwrap_err();
    assert_eq!(
        unsupported.to_string(),
        "unsupported required frontend capability"
    );

    let history = FrontendHistoryError::History(TaskHistoryReadError::ExpiredCursor);
    let boxed: Box<dyn Error> = history.into();
    assert!(boxed.to_string().contains("history cursor"));
    assert_eq!(
        boxed
            .source()
            .and_then(|source| source.downcast_ref::<TaskHistoryReadError>()),
        Some(&TaskHistoryReadError::ExpiredCursor)
    );
    assert_eq!(
        FrontendSnapshotError::TaskNotFound.to_string(),
        "task does not exist in this session"
    );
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
