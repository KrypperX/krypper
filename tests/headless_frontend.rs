use krypper::frontend::{
    FrontendHistoryError, FrontendInitError, FrontendProtocol, FRONTEND_PROTOCOL_VERSION,
    TASK_HISTORY_CAPABILITY,
};
use krypper::streaming::{
    EventSink, StreamEmitter, StreamEnvelope, StreamEvent, TaskHistoryReadError,
};
use krypper::task_lifecycle::{TaskSession, TaskState};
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
