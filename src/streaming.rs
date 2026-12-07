//! Opt-in, transport-neutral streaming envelopes.
//!
//! This module does not own task state or grant tool permissions. Consumers
//! project existing runtime observations into events and deliver them using
//! their own transport. No event is persisted by this module.

mod emitter;
mod events;
mod projection;
mod provider;
mod reader;
mod replay;
mod sink;

pub use crate::brain::provider_streaming::{
    provider_text_delta, ArgumentsError, ResponsesArguments, ResponsesCallBatch,
    ResponsesFinalActions,
};
pub use crate::contracts::sse::{consume_sse, SseDecodeError, SseDecoder, SseFrame, SseReadError};
pub use crate::task_lifecycle::TaskActivityKind;
pub use emitter::{
    EmitError, EventSink, ProcessOutputEventObserver, StreamEmitter,
    MAX_PROCESS_OUTPUT_CORRELATION_ID_BYTES,
};
pub(crate) use events::STREAM_ENVELOPE_VERSION;
pub use events::{
    ItemKind, ProcessOutputStream, StreamEnvelope, StreamEvent, TaskInvocationOutcome,
    TaskLifecycleTransition,
};
pub use krypper_sandbox::{ProcessOutputChunk, ProcessOutputObserver};
pub(crate) use projection::project_task_outcome;
pub use projection::{
    emit_activity_positions, emit_changed_activity_positions, emit_task_history_page,
    snapshot_positions, ActivityPosition,
};
pub(crate) use projection::{project_task_activity_event, project_task_lifecycle_event};
pub use provider::emit_provider_text_delta;
pub use reader::{JsonlEventReadError, JsonlEventReader};
pub(crate) use replay::{history_cursor_at_validated_positions, read_checkpoint_history_page};
pub use replay::{
    prepare_live_task_history_page, read_task_history_page, LiveTaskHistoryDeliveryError,
    LiveTaskHistoryPage, LiveTaskHistoryProgress, TaskHistoryCursor, TaskHistoryPage,
    TaskHistoryReadError, MAX_HISTORY_PAGE_PER_LOG,
};
pub use sink::{write_activity_positions, JsonlSink, TextSink};

#[cfg(test)]
mod tests;
