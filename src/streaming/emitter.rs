use super::events::{StreamEnvelope, StreamEvent};
use crate::streaming::ProcessOutputStream;
use krypper_sandbox::ProcessOutputObserver;
use std::ops::ControlFlow;
use uuid::Uuid;

pub const MAX_PROCESS_OUTPUT_CORRELATION_ID_BYTES: usize = 128;

/// Synchronous, fallible sink. `send` completes before the producer can
/// deliver another event; this interface adds no queue, retry, or replay.
/// A slow sink therefore applies backpressure to its producer. Cancellation
/// and timeouts are outside this interface, so a blocked `send` must return
/// before its caller can make progress. The producer decides how to respond
/// to cancellation and disconnection; this sink never runs tools.
pub trait EventSink {
    type Error;
    fn send(&mut self, event: &StreamEnvelope) -> Result<(), Self::Error>;
}

/// Assigns stream-local sequence numbers only after a successful sink write.
///
/// # Invariants
/// - The first successfully delivered envelope has sequence 1.
/// - A rejected delivery does not consume its sequence number; a subsequent
///   successful delivery may reuse that number.
/// - A failed writer can still have partially emitted bytes, so this is not
///   an atomic-delivery, replay, or exactly-once guarantee.
/// - Sequence overflow fails closed rather than wrapping.
///
/// These numbers are independent of TaskSession lifecycle/activity positions.
pub struct StreamEmitter<S> {
    sink: S,
    next_sequence: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum EmitError<E> {
    SequenceExhausted,
    Sink(E),
}

impl<S: EventSink> StreamEmitter<S> {
    pub fn new(sink: S) -> Self {
        Self {
            sink,
            next_sequence: 1,
        }
    }

    /// Delivers an event and returns its sequence number on success.
    ///
    /// # Errors
    /// Returns `SequenceExhausted` before writing when no next sequence can
    /// be reserved, or `Sink` when the downstream consumer rejects delivery.
    /// In either case the next sequence remains unchanged.
    pub fn emit(&mut self, event: StreamEvent) -> Result<u64, EmitError<S::Error>> {
        let next = self
            .next_sequence
            .checked_add(1)
            .ok_or(EmitError::SequenceExhausted)?;
        let sequence = self.next_sequence;
        self.sink
            .send(&StreamEnvelope {
                version: 1,
                sequence,
                event,
            })
            .map_err(EmitError::Sink)?;
        self.next_sequence = next;
        Ok(sequence)
    }

    /// Returns the underlying sink without performing another write.
    pub fn into_inner(self) -> S {
        self.sink
    }
}

/// Adapts supervised process chunks into stream events without adding a queue or retry.
/// A rejected event is retained for the caller and stops the process after cleanup.
/// Correlation IDs are bounded to keep each emitted envelope finite.
pub struct ProcessOutputEventObserver<'a, S: EventSink> {
    emitter: &'a mut StreamEmitter<S>,
    item_id: String,
    task_id: String,
    turn_id: String,
    failure: Option<EmitError<S::Error>>,
}

impl<'a, S: EventSink> ProcessOutputEventObserver<'a, S> {
    pub fn new(
        emitter: &'a mut StreamEmitter<S>,
        item_id: impl Into<String>,
        task_id: Uuid,
        turn_id: Uuid,
    ) -> Result<Self, &'static str> {
        let item_id = bounded_correlation_id(item_id.into())?;
        Ok(Self {
            emitter,
            item_id,
            task_id: task_id.to_string(),
            turn_id: turn_id.to_string(),
            failure: None,
        })
    }

    /// Returns the first sink error after the process has stopped and cleanup has completed.
    pub fn take_error(&mut self) -> Option<EmitError<S::Error>> {
        self.failure.take()
    }
}

fn bounded_correlation_id(value: String) -> Result<String, &'static str> {
    if value.is_empty()
        || value.len() > MAX_PROCESS_OUTPUT_CORRELATION_ID_BYTES
        || value.chars().any(char::is_control)
    {
        return Err(
            "process output correlation IDs must be nonempty, control-free, and at most 128 bytes",
        );
    }
    Ok(value)
}

impl<S: EventSink> ProcessOutputObserver for ProcessOutputEventObserver<'_, S> {
    fn on_output(
        &mut self,
        run_id: Uuid,
        output_sequence: u64,
        stream: ProcessOutputStream,
        bytes: &[u8],
    ) -> ControlFlow<()> {
        if self.failure.is_some() {
            return ControlFlow::Break(());
        }
        match self.emitter.emit(StreamEvent::ProcessOutputDelta {
            item_id: self.item_id.clone(),
            task_id: self.task_id.clone(),
            turn_id: self.turn_id.clone(),
            run_id: run_id.to_string(),
            output_sequence,
            stream,
            bytes: bytes.to_vec(),
        }) {
            Ok(_) => ControlFlow::Continue(()),
            Err(error) => {
                self.failure = Some(error);
                ControlFlow::Break(())
            }
        }
    }
}

#[cfg(test)]
impl<S> StreamEmitter<S> {
    pub(super) fn next_sequence(&self) -> u64 {
        self.next_sequence
    }
}
