use super::*;
use crate::task_lifecycle::{TaskSession, TaskState, TurnActivitySummary, TurnOutcome, TurnState};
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

fn complete_turn(session: &mut TaskSession, id: Uuid, activity: &[TurnActivitySummary]) {
    let task = session.get_task_mut(id).unwrap();
    let turn = task.create_turn().unwrap();
    task.transition_turn(turn, TurnState::Running).unwrap();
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
