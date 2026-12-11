use crate::task_lifecycle::{TaskActivityKind, TaskState, TurnState};
pub use krypper_sandbox::ProcessOutputStream;
use serde::{Deserialize, Serialize};

pub(crate) const STREAM_ENVELOPE_VERSION: u8 = 1;

/// A stream-local monotonic sequence. It is not a TaskSession history position.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamEnvelope {
    pub version: u8,
    pub sequence: u64,
    #[serde(flatten)]
    pub event: StreamEvent,
}

/// The presentation protocol; payloads must be sanitized before emission.
/// Do not include prompts, secrets, raw workspace paths, or tool arguments
/// in metadata events.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEvent {
    TurnStarted {
        task_id: String,
        turn_id: String,
    },
    ItemStarted {
        item_id: String,
        kind: ItemKind,
    },
    TextDelta {
        item_id: String,
        text: String,
    },
    ToolOutputDelta {
        item_id: String,
        text: String,
    },
    /// Raw, bounded bytes read from one process stream. The process-local
    /// sequence records supervisor delivery order, independent of the outer
    /// stream-envelope sequence.
    ProcessOutputDelta {
        item_id: String,
        task_id: String,
        turn_id: String,
        run_id: String,
        output_sequence: u64,
        stream: ProcessOutputStream,
        bytes: Vec<u8>,
    },
    ItemCompleted {
        item_id: String,
    },
    TurnCompleted {
        task_id: String,
        turn_id: String,
        status: String,
    },
    StreamError {
        code: String,
    },
    /// Final provider-reported counts for one explicitly selected decision.
    /// Details are subsets of their aggregates; absent counts are unknown.
    TaskModelUsageFinal {
        task_id: String,
        turn_id: String,
        decision: u64,
        attempt: u64,
        provider: String,
        model: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        prompt_tokens: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        completion_tokens: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        total_tokens: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cached_prompt_tokens: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning_completion_tokens: Option<u64>,
    },
    /// Final, metadata-only outcome of a task invocation. A saved pause is not task success.
    TaskOutcome {
        task_id: String,
        turn_id: String,
        outcome: TaskInvocationOutcome,
    },
    /// Read-only high-water marks from the authoritative task snapshot.
    /// Lifecycle and activity positions belong to independent histories.
    ActivityPositionUpdated {
        task_id: String,
        lifecycle_position: u64,
        activity_position: u64,
    },
    /// One authoritative task or turn transition. `history_position` belongs
    /// only to this task's lifecycle history, not to the activity history.
    TaskLifecycleChanged {
        task_id: String,
        history_position: u64,
        transition: TaskLifecycleTransition,
    },
    /// One metadata-only action summary. `activity_position` belongs only to
    /// this task's activity history, not to its lifecycle history.
    TaskActivityRecorded {
        task_id: String,
        turn_id: String,
        activity_position: u64,
        kind: TaskActivityKind,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
    },
}

/// Safe lifecycle data projected from a TaskSession history record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TaskLifecycleTransition {
    Task {
        from: TaskState,
        to: TaskState,
    },
    TurnCreated {
        turn_id: String,
        state: TurnState,
    },
    Turn {
        turn_id: String,
        from: TurnState,
        to: TurnState,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    Message,
    Tool,
}

/// A saved continuation boundary or a terminal state from TaskSession.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskInvocationOutcome {
    Paused,
    Succeeded,
    Failed,
    Cancelled,
}
