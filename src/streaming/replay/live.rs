//! Bounded delivery of acknowledged live TaskSession metadata.

use super::{read_task_history_page, TaskHistoryCursor, TaskHistoryReadError};
use crate::streaming::emitter::{EmitError, EventSink, StreamEmitter};
use crate::streaming::events::StreamEvent;
use crate::streaming::projection::{project_task_activity_event, project_task_lifecycle_event};
use crate::task_lifecycle::TaskSession;
use uuid::Uuid;

/// An owned, bounded page prepared from an existing live task. The task
/// owner can release its session borrow before calling the consumer.
#[derive(Debug)]
pub struct LiveTaskHistoryPage {
    events: Vec<(StreamEvent, TaskHistoryCursor)>,
    after: TaskHistoryCursor,
    has_more: bool,
}

/// Progress after a consumer has accepted a page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiveTaskHistoryProgress {
    pub acknowledged: TaskHistoryCursor,
    /// Whether more records were already available when this page was prepared.
    /// A live task can append new records even when this is false.
    pub has_more: bool,
}

/// A rejected delivery and the positions that were successfully acknowledged.
#[derive(Debug, PartialEq, Eq)]
pub struct LiveTaskHistoryDeliveryError<E> {
    pub acknowledged: TaskHistoryCursor,
    pub cause: EmitError<E>,
}

/// Prepare one page from the authoritative in-memory TaskSession histories.
/// The caller must already have access to this task. Pass the last
/// acknowledged cursor on reconnect. A cursor from a restored or different
/// live session is rejected before any delivery; the consumer can then
/// explicitly rebuild its view rather than silently skipping a gap.
///
/// This does not persist events, run actions, add a queue or replay transient
/// text/process output. The limit applies separately to both metadata logs.
pub fn prepare_live_task_history_page(
    session: &TaskSession,
    task_id: Uuid,
    after: Option<TaskHistoryCursor>,
    limit_per_log: usize,
) -> Result<LiveTaskHistoryPage, TaskHistoryReadError> {
    let page = read_task_history_page(session, task_id, after, limit_per_log)?;
    let after = after.unwrap_or(TaskHistoryCursor {
        lifecycle_position: 0,
        activity_position: 0,
        ..page.next
    });
    let mut position = after;
    let mut events = Vec::with_capacity(page.lifecycle.len() + page.activity.len());
    for event in page.lifecycle {
        position.lifecycle_position = event.sequence();
        events.push((project_task_lifecycle_event(event), position));
    }
    for event in page.activity {
        position.activity_position = event.sequence();
        events.push((project_task_activity_event(event), position));
    }
    Ok(LiveTaskHistoryPage {
        events,
        after,
        has_more: page.has_more,
    })
}

impl LiveTaskHistoryPage {
    /// Deliver lifecycle records before activity records without implying a
    /// total order. Only a successful sink return advances acknowledgement.
    /// On failure, prepare a new page using the returned cursor. A sink that
    /// writes before returning an error may still have delivered that event;
    /// deduplicate at the receiver by task and the corresponding history
    /// position, never by the emitter's invocation-local sequence.
    pub fn deliver<S: EventSink>(
        self,
        emitter: &mut StreamEmitter<S>,
    ) -> Result<LiveTaskHistoryProgress, LiveTaskHistoryDeliveryError<S::Error>> {
        self.deliver_with(|event| emitter.emit(event).map(|_| ()))
    }

    // Let a frontend multiplex these records through its existing emitter.
    pub(crate) fn deliver_with<E>(
        self,
        mut emit: impl FnMut(StreamEvent) -> Result<(), EmitError<E>>,
    ) -> Result<LiveTaskHistoryProgress, LiveTaskHistoryDeliveryError<E>> {
        let mut acknowledged = self.after;
        for (event, position) in self.events {
            if let Err(cause) = emit(event) {
                return Err(LiveTaskHistoryDeliveryError {
                    acknowledged,
                    cause,
                });
            }
            acknowledged = position;
        }
        Ok(LiveTaskHistoryProgress {
            acknowledged,
            has_more: self.has_more,
        })
    }
}
