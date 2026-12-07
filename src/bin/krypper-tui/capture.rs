//! Read-only presentation of one explicitly selected, recorded event stream.

use krypper::streaming::TaskInvocationOutcome;
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
use krypper::streaming::{JsonlEventReader, StreamEvent};
use std::io;
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
use std::num::NonZeroUsize;
use std::path::Path;
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
use uuid::Uuid;

#[cfg(any(test, target_os = "linux", target_os = "macos"))]
const MAX_CAPTURE_BYTES: usize = 256 * 1024;
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
const MAX_EVENTS: u64 = 1024;
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
const MAX_TEXT_BYTES: usize = 4096;

pub(super) struct EventCapture {
    text: String,
    outcome: Option<TaskInvocationOutcome>,
}

impl EventCapture {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = path;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "event capture view is available only on Linux and macOS",
            ))
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            use std::fs::OpenOptions;
            use std::io::Read;
            use std::os::unix::fs::OpenOptionsExt;

            // A user-selected path may name a FIFO, device or directory.
            // Open nonblocking and verify the descriptor before reading.
            let mut bytes = Vec::new();
            let result: io::Result<()> = (|| {
                let file = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
                    .open(path)?;
                if !file.metadata()?.is_file() {
                    return Err(invalid("event capture must be a regular file"));
                }
                file.take((MAX_CAPTURE_BYTES + 1) as u64)
                    .read_to_end(&mut bytes)?;
                Ok(())
            })();
            result.map_err(|error| {
                io::Error::new(error.kind(), "could not read a regular event capture file")
            })?;
            Self::decode(&bytes)
        }
    }

    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    fn decode(bytes: &[u8]) -> io::Result<Self> {
        if bytes.is_empty() || bytes.len() > MAX_CAPTURE_BYTES {
            return Err(invalid("invalid event capture size"));
        }
        let budget = NonZeroUsize::new(MAX_CAPTURE_BYTES).unwrap_or(NonZeroUsize::MIN);
        let mut reader = JsonlEventReader::new(bytes, budget);
        let mut task = None;
        let mut last_text_item = None;
        let mut capture = Self {
            text: String::new(),
            outcome: None,
        };
        while let Some(envelope) = reader
            .next_event()
            .map_err(|error| invalid(error.to_string()))?
        {
            if envelope.sequence > MAX_EVENTS || capture.outcome.is_some() {
                return Err(invalid(
                    "too many events or events after the recorded outcome",
                ));
            }
            match envelope.event {
                StreamEvent::TextDelta { item_id, text } => {
                    if text.is_empty() {
                        continue;
                    }
                    if last_text_item.as_ref().is_some_and(|id| id != &item_id) {
                        if capture.text.len() == MAX_TEXT_BYTES {
                            return Err(invalid("oversized event capture text"));
                        }
                        capture.text.push('\n');
                    }
                    last_text_item = Some(item_id);
                    for ch in text.chars() {
                        let ch = if ch == '\t' { ' ' } else { ch };
                        if (ch.is_control() && ch != '\n')
                            || capture.text.len() + ch.len_utf8() > MAX_TEXT_BYTES
                        {
                            return Err(invalid("unsafe or oversized event capture text"));
                        }
                        capture.text.push(ch);
                    }
                }
                StreamEvent::TaskOutcome {
                    task_id, outcome, ..
                } => {
                    bind_task(&mut task, &task_id)?;
                    capture.outcome = Some(outcome);
                }
                StreamEvent::TurnStarted { task_id, .. }
                | StreamEvent::TurnCompleted { task_id, .. }
                | StreamEvent::ProcessOutputDelta { task_id, .. }
                | StreamEvent::ActivityPositionUpdated { task_id, .. }
                | StreamEvent::TaskLifecycleChanged { task_id, .. }
                | StreamEvent::TaskActivityRecorded { task_id, .. } => {
                    bind_task(&mut task, &task_id)?;
                }
                // No raw tool, process, diagnostic or approval data is shown.
                _ => {}
            }
        }
        Ok(capture)
    }

    pub(super) fn text(&self) -> &str {
        if self.text.is_empty() {
            "No reply text recorded."
        } else {
            &self.text
        }
    }

    pub(super) fn outcome_text(&self) -> &'static str {
        match self.outcome {
            Some(TaskInvocationOutcome::Paused) => "Recorded outcome: paused",
            Some(TaskInvocationOutcome::Succeeded) => "Recorded outcome: succeeded",
            Some(TaskInvocationOutcome::Failed) => "Recorded outcome: failed",
            Some(TaskInvocationOutcome::Cancelled) => "Recorded outcome: cancelled",
            None => "No outcome recorded",
        }
    }
}

#[cfg(any(test, target_os = "linux", target_os = "macos"))]
fn bind_task(task: &mut Option<Uuid>, id: &str) -> io::Result<()> {
    let id = Uuid::parse_str(id).map_err(|_| invalid("invalid captured task identity"))?;
    if task.is_some_and(|previous| previous != id) {
        return Err(invalid("capture contains multiple task identities"));
    }
    *task = Some(id);
    Ok(())
}

#[cfg(any(test, target_os = "linux", target_os = "macos"))]
fn invalid(message: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use krypper::streaming::{JsonlSink, StreamEmitter};

    fn encode(events: impl IntoIterator<Item = StreamEvent>) -> Vec<u8> {
        let mut emitter = StreamEmitter::new(JsonlSink::new(Vec::new()));
        for event in events {
            emitter.emit(event).unwrap();
        }
        emitter.into_inner().into_inner()
    }

    fn delta(text: &str) -> StreamEvent {
        StreamEvent::TextDelta {
            item_id: "answer".into(),
            text: text.into(),
        }
    }

    fn outcome(task: Uuid) -> StreamEvent {
        StreamEvent::TaskOutcome {
            task_id: task.to_string(),
            turn_id: Uuid::new_v4().to_string(),
            outcome: TaskInvocationOutcome::Succeeded,
        }
    }

    #[test]
    fn recorded_text_and_outcome_are_read_only_with_no_implicit_success() {
        let text = delta("first\n\tsecond");
        let capture = EventCapture::decode(&encode([text.clone()])).unwrap();
        assert_eq!(capture.text(), "first\n second");
        assert_eq!(capture.outcome_text(), "No outcome recorded");
        let capture = EventCapture::decode(&encode([text, outcome(Uuid::new_v4())])).unwrap();
        assert_eq!(capture.outcome_text(), "Recorded outcome: succeeded");
    }

    #[test]
    fn preserves_text_item_boundaries_without_rendering_ids() {
        let other = |text: &str| StreamEvent::TextDelta {
            item_id: "other".into(),
            text: text.into(),
        };
        let capture = EventCapture::decode(&encode([
            delta("fir"),
            other(""),
            delta("st"),
            other("second"),
            delta("back"),
        ]))
        .unwrap();
        assert_eq!(capture.text(), "first\nsecond\nback");
        assert!(EventCapture::decode(&encode([
            delta(&"x".repeat(MAX_TEXT_BYTES - 1)),
            other("y"),
        ]))
        .is_err());
    }

    #[test]
    fn rejects_wrong_task_late_text_controls_and_oversized_input() {
        let start = StreamEvent::ActivityPositionUpdated {
            task_id: Uuid::new_v4().to_string(),
            lifecycle_position: 1,
            activity_position: 0,
        };
        assert!(EventCapture::decode(&encode([start, outcome(Uuid::new_v4())])).is_err());
        assert!(EventCapture::decode(&encode([outcome(Uuid::new_v4()), delta("late")])).is_err());
        assert!(EventCapture::decode(&encode([delta("hidden\x1b[0m")])).is_err());
        assert!(EventCapture::decode(&encode([delta(&"x".repeat(MAX_TEXT_BYTES + 1))])).is_err());
        assert!(EventCapture::decode(&vec![0; MAX_CAPTURE_BYTES + 1]).is_err());
        let mut partial = encode([delta("incomplete")]);
        partial.pop();
        assert!(EventCapture::decode(&partial).is_err());
    }
}
