use super::*;
use crate::task_lifecycle::{TaskSession, TaskState, TurnActivitySummary, TurnOutcome, TurnState};
use std::collections::BTreeSet;
use uuid::Uuid;

fn start_task(session: &mut TaskSession) -> Uuid {
    let task = session.create_task("private goal");
    let id = task.id();
    session
        .get_task_mut(id)
        .unwrap()
        .transition(TaskState::Running)
        .unwrap();
    id
}

fn start_turn(session: &mut TaskSession, task_id: Uuid) -> Uuid {
    let task = session.get_task_mut(task_id).unwrap();
    let turn_id = task.create_turn().unwrap();
    task.transition_turn(turn_id, TurnState::Running).unwrap();
    turn_id
}

fn complete_turn(session: &mut TaskSession, id: Uuid, activity: &[TurnActivitySummary]) {
    let turn = start_turn(session, id);
    session
        .complete_turn_with_activity(
            id,
            turn,
            TurnOutcome::Success {
                result: "private result".to_owned(),
            },
            activity,
        )
        .unwrap();
}

#[test]
fn task_history_pages_preserve_both_authoritative_logs_without_acknowledging_reads() {
    let mut session = TaskSession::new();
    let id = start_task(&mut session);
    complete_turn(&mut session, id, &[TurnActivitySummary::Completed]);
    let before = session.snapshot();
    let p1 = read_task_history_page(&session, id, None, 1).unwrap();
    assert_eq!(p1.lifecycle.len(), 1);
    assert_eq!(p1.activity.len(), 1);
    assert!(p1.has_more);

    let p2 = read_task_history_page(&session, id, Some(p1.next), 2).unwrap();
    let retry = read_task_history_page(&session, id, Some(p1.next), 2).unwrap();
    assert_eq!(p2.lifecycle, retry.lifecycle);
    assert_eq!(p2.activity, retry.activity);
    assert_eq!(p2.next, retry.next);
    assert!(p2.activity.is_empty());

    let mut lifecycle = Vec::from(p1.lifecycle);
    lifecycle.extend_from_slice(p2.lifecycle);
    let p3 = read_task_history_page(&session, id, Some(p2.next), 2).unwrap();
    lifecycle.extend_from_slice(p3.lifecycle);
    assert!(!p3.has_more);
    let task = session.get_task(id).unwrap();
    assert_eq!(lifecycle, task.history());
    assert_eq!(p1.activity, task.activity_history());
    assert_eq!(
        p3.next.lifecycle_position(),
        task.history().last().unwrap().sequence()
    );
    assert_eq!(p3.next.activity_position(), 1);
    let empty = read_task_history_page(&session, id, Some(p3.next), 1).unwrap();
    assert!(empty.lifecycle.is_empty() && empty.activity.is_empty());
    assert_eq!(empty.next, p3.next);
    assert_eq!(session.snapshot(), before);

    let cursor = p3.next;
    complete_turn(&mut session, id, &[TurnActivitySummary::Completed]);
    let resumed = read_task_history_page(&session, id, Some(cursor), 4).unwrap();
    assert_eq!(
        resumed.lifecycle.first().unwrap().sequence(),
        cursor.lifecycle_position() + 1
    );
    assert_eq!(
        resumed.activity.first().unwrap().sequence(),
        cursor.activity_position() + 1
    );
}

#[test]
fn task_history_cursors_are_task_scoped_and_page_size_is_bounded() {
    use TaskHistoryReadError as Error;
    let mut session = TaskSession::new();
    let first = start_task(&mut session);
    let second = start_task(&mut session);
    let cursor = read_task_history_page(&session, first, None, 1)
        .unwrap()
        .next;
    assert_eq!(
        read_task_history_page(&session, second, Some(cursor), 1).unwrap_err(),
        Error::CursorForDifferentTask
    );
    assert_eq!(
        read_task_history_page(&session, Uuid::nil(), None, 1).unwrap_err(),
        Error::TaskNotFound
    );
    for invalid in [0, MAX_HISTORY_PAGE_PER_LOG + 1, usize::MAX] {
        assert_eq!(
            read_task_history_page(&session, first, None, invalid).unwrap_err(),
            Error::InvalidLimit
        );
    }
}

#[cfg(unix)]
#[test]
fn checkpoint_restore_requires_rebase_and_rejects_cursors_from_sibling_continuations() {
    use TaskHistoryReadError as Error;
    let dir = crate::test_support::TempDir::new();
    let mut session = TaskSession::new_in_workspace(dir.path()).unwrap();
    let id = start_task(&mut session);
    complete_turn(&mut session, id, &[TurnActivitySummary::Continued]);
    let before = read_task_history_page(&session, id, None, 8).unwrap();
    let checkpoint = session.export_checkpoint().unwrap();
    let left = TaskSession::restore_checkpoint_in_workspace(&checkpoint, dir.path()).unwrap();
    let right = TaskSession::restore_checkpoint_in_workspace(&checkpoint, dir.path()).unwrap();
    assert_eq!(left.id(), session.id());
    assert_eq!(right.id(), session.id());

    assert_eq!(
        read_task_history_page(&left, id, Some(before.next), 8).unwrap_err(),
        Error::ExpiredCursor
    );
    let rebased = read_task_history_page(&left, id, None, 8).unwrap();
    assert_eq!(rebased.lifecycle, before.lifecycle);
    assert_eq!(rebased.activity, before.activity);
    assert_eq!(
        read_task_history_page(&right, id, Some(rebased.next), 8).unwrap_err(),
        Error::ExpiredCursor
    );
}

#[cfg(unix)]
#[test]
fn checkpoint_restore_reprojects_call_ids_and_deduplicates_by_history_position() {
    let workspace = crate::test_support::TempDir::new();
    let mut session = TaskSession::new_in_workspace(workspace.path()).unwrap();
    let task_id = start_task(&mut session);
    let first_turn = start_turn(&mut session, task_id);
    session
        .complete_turn_with_correlated_activity(
            task_id,
            first_turn,
            TurnOutcome::Success {
                result: "completed before restart".to_owned(),
            },
            &[crate::core::task::CorrelatedTurnActivity {
                summary: TurnActivitySummary::FileCreated { bytes_written: 5 },
                tool_call_id: Some(crate::ToolCallId::parse("call-before-restart").unwrap()),
            }],
        )
        .unwrap();

    let before = read_task_history_page(&session, task_id, None, 8).unwrap();
    assert_eq!(before.next.lifecycle_position(), 4);
    assert_eq!(before.next.activity_position(), 1);
    let mut original_emitter = StreamEmitter::new(RecordingSink::default());
    emit_task_history_page(&before, &mut original_emitter).unwrap();
    let original_events = original_emitter.into_inner().0;
    assert_eq!(
        original_events
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        [1, 2, 3, 4, 5]
    );
    assert!(original_events.iter().any(|event| matches!(
        &event.event,
        StreamEvent::TaskActivityRecorded {
            activity_position: 1,
            tool_call_id: Some(id),
            ..
        } if id == "call-before-restart"
    )));

    let checkpoint = session.export_checkpoint().unwrap();
    let mut restored =
        TaskSession::restore_checkpoint_in_workspace(&checkpoint, workspace.path()).unwrap();
    assert_eq!(
        read_task_history_page(&restored, task_id, Some(before.next), 8).unwrap_err(),
        TaskHistoryReadError::ExpiredCursor
    );

    let mut resumed_emitter = StreamEmitter::new(RecordingSink::default());
    let rebased_cursor = {
        let rebased = read_task_history_page(&restored, task_id, None, 8).unwrap();
        assert_eq!(rebased.lifecycle, before.lifecycle);
        assert_eq!(rebased.activity, before.activity);
        emit_task_history_page(&rebased, &mut resumed_emitter).unwrap();
        rebased.next
    };

    let second_turn = start_turn(&mut restored, task_id);
    restored
        .complete_turn_with_correlated_activity(
            task_id,
            second_turn,
            TurnOutcome::Success {
                result: "completed after restart".to_owned(),
            },
            &[crate::core::task::CorrelatedTurnActivity {
                summary: TurnActivitySummary::FileCreated { bytes_written: 6 },
                tool_call_id: Some(crate::ToolCallId::parse("call-after-restart").unwrap()),
            }],
        )
        .unwrap();

    let continuation = read_task_history_page(&restored, task_id, Some(rebased_cursor), 8).unwrap();
    assert_eq!(continuation.next.lifecycle_position(), 7);
    assert_eq!(continuation.next.activity_position(), 2);
    assert_eq!(
        continuation
            .activity
            .iter()
            .map(|event| event.sequence())
            .collect::<Vec<_>>(),
        [2]
    );
    emit_task_history_page(&continuation, &mut resumed_emitter).unwrap();

    let resumed_events = resumed_emitter.into_inner().0;
    assert_eq!(
        resumed_events
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        [1, 2, 3, 4, 5, 6, 7, 8, 9]
    );
    assert!(resumed_events[..5].iter().any(|event| matches!(
        &event.event,
        StreamEvent::TaskActivityRecorded {
            activity_position: 1,
            tool_call_id: Some(id),
            ..
        } if id == "call-before-restart"
    )));
    assert!(resumed_events[5..].iter().any(|event| matches!(
        &event.event,
        StreamEvent::TaskActivityRecorded {
            activity_position: 2,
            tool_call_id: Some(id),
            ..
        } if id == "call-after-restart"
    )));

    let identity = |event: &StreamEnvelope| match &event.event {
        StreamEvent::TaskLifecycleChanged {
            task_id,
            history_position,
            ..
        } => (task_id.clone(), 0_u8, *history_position),
        StreamEvent::TaskActivityRecorded {
            task_id,
            activity_position,
            ..
        } => (task_id.clone(), 1_u8, *activity_position),
        _ => unreachable!("history projection only emits lifecycle and activity records"),
    };
    let mut seen: BTreeSet<_> = original_events.iter().map(identity).collect();
    assert_eq!(seen.len(), original_events.len());
    for event in &resumed_events[..original_events.len()] {
        assert!(
            !seen.insert(identity(event)),
            "restored history must be recognized as the already delivered prefix"
        );
    }
    for event in &resumed_events[original_events.len()..] {
        assert!(
            seen.insert(identity(event)),
            "post-restart activity must receive a new authoritative history position"
        );
    }
}
