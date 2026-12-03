use super::arguments::ArgumentsError;
use super::batch::ResponsesCallBatch;
use crate::contracts::sse::SseFrame;

/// Stateful, fail-closed assembler for one OpenAI Responses function-call stream.
///
/// This is a provider-data boundary, not an execution boundary. Callers must
/// validate each returned action against the normal tool schema and permissions.
pub struct ResponsesFinalActions {
    batch: ResponsesCallBatch,
    finished: bool,
    failed: bool,
}

impl ResponsesFinalActions {
    pub fn new(max_calls: usize, max_bytes_per_call: usize) -> Self {
        Self {
            batch: ResponsesCallBatch::new(max_calls, max_bytes_per_call),
            finished: false,
            failed: false,
        }
    }

    #[allow(clippy::type_complexity)]
    /// Consume one frame in provider order, returning untrusted actions only
    /// after successful response completion and all per-call done events.
    pub fn consume(
        &mut self,
        frame: &SseFrame,
    ) -> Result<Option<Vec<(String, String, serde_json::Value)>>, ArgumentsError> {
        self.consume_with_metadata(frame)?
            .map(|calls| {
                calls
                    .into_iter()
                    .map(|(tool_call_id, name, arguments)| {
                        tool_call_id
                            .map(|id| (id.as_str().to_owned(), name, arguments))
                            .ok_or(ArgumentsError::InvalidEvent)
                    })
                    .collect()
            })
            .transpose()
    }

    /// Consume one frame and return validated optional provider call IDs only
    /// after successful response completion and all per-call done events.
    #[allow(clippy::type_complexity)]
    pub fn consume_with_metadata(
        &mut self,
        frame: &SseFrame,
    ) -> Result<
        Option<
            Vec<(
                Option<crate::contracts::tool_call_id::ToolCallId>,
                String,
                serde_json::Value,
            )>,
        >,
        ArgumentsError,
    > {
        if self.finished || self.failed {
            return Err(ArgumentsError::InvalidEvent);
        }
        let event = frame.event.as_deref();
        if matches!(
            event,
            Some("response.failed" | "response.incomplete" | "error")
        ) {
            self.failed = true;
            return Err(ArgumentsError::InvalidEvent);
        }
        // Never accept argument fragments before their registered output item.
        if event == Some("response.function_call_arguments.delta") {
            let value: serde_json::Value =
                serde_json::from_str(&frame.data).map_err(|_| ArgumentsError::InvalidEvent)?;
            let index = value
                .get("output_index")
                .and_then(serde_json::Value::as_u64)
                .ok_or(ArgumentsError::InvalidEvent)?;
            if !self.batch.call_ids.contains_key(&index) {
                self.failed = true;
                return Err(ArgumentsError::UnexpectedIndex);
            }
        }
        let result = match event {
            Some("response.output_item.added") => self
                .batch
                .register_call_with_optional_id(frame)
                .map(|_| None),
            Some("response.function_call_arguments.delta") => self.batch.push(frame).map(|_| None),
            Some("response.function_call_arguments.done") => {
                self.batch.complete(frame).map(|_| None)
            }
            Some("response.output_item.done") => self
                .batch
                .complete_output_item_with_optional_id(frame)
                .map(|_| None),
            Some("response.completed") => {
                if self.batch.calls.is_empty() {
                    Err(ArgumentsError::InvalidEvent)
                } else {
                    self.batch
                        .finalized_named_calls_with_optional_ids(frame)
                        .map(Some)
                }
            }
            _ => Ok(None),
        };
        match result {
            Ok(actions) => {
                if actions.is_some() {
                    self.finished = true;
                }
                Ok(actions)
            }
            Err(error) => {
                self.failed = true;
                Err(error)
            }
        }
    }
}
