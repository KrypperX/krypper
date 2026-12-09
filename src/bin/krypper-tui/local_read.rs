//! Presentation adapter for one synchronous, caller-directed local read.

use crate::{capture::EventCapture, view::PreviewHistory};
use krypper::streaming::{JsonlEventReader, StreamEvent, TaskInvocationOutcome};
use krypper::task_lifecycle::TaskState;
use ratatui::text::{Line, Text};
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::path::Path;

const OUTPUT_BUDGET: usize = 16 * 1024;
const RECORD_BUDGET: NonZeroUsize = NonZeroUsize::new(4096).unwrap();

#[derive(Default)]
struct Frames(Vec<u8>);

impl Write for Frames {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > OUTPUT_BUDGET.saturating_sub(self.0.len()) {
            return Err(io::Error::other("local read event budget exceeded"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) struct ReadResult {
    pub(super) text: String,
    pub(super) state: Option<TaskState>,
}

pub(super) fn submit(workspace: &Path, path: &str) -> Result<ReadResult, ()> {
    let mut frames = Frames::default();
    let code = match krypper::cli::run_tui_local_read(workspace, path, &mut frames) {
        Ok(code) => code,
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => return Err(()),
        Err(_) => return Ok(unknown()),
    };
    Ok(present(&frames.0, code).unwrap_or_else(unknown))
}

fn present(frames: &[u8], code: i32) -> Option<ReadResult> {
    let mut reader = JsonlEventReader::new(frames, RECORD_BUDGET);
    let mut capture = EventCapture::live();
    let mut state = None;
    while let Some(event) = reader.next_event().ok()? {
        match &event.event {
            StreamEvent::TaskOutcome { outcome, .. } => {
                state = match (outcome, code) {
                    (TaskInvocationOutcome::Succeeded, 0) => Some(TaskState::Succeeded),
                    (TaskInvocationOutcome::Failed, 1) => Some(TaskState::Failed),
                    (TaskInvocationOutcome::Cancelled, 130) => Some(TaskState::Cancelled),
                    _ => None,
                };
            }
            StreamEvent::TaskLifecycleChanged { .. }
            | StreamEvent::TaskActivityRecorded { .. }
            | StreamEvent::ActivityPositionUpdated { .. } => {}
            _ => return None,
        }
        capture.apply(event).ok()?;
    }
    Some(ReadResult {
        state: Some(state?),
        text: capture.display_text()?.trim_end().to_owned(),
    })
}

fn unknown() -> ReadResult {
    ReadResult {
        text: "No task outcome available.".into(),
        state: None,
    }
}

pub(super) fn conversation<'a>(
    history: &'a PreviewHistory,
    prompt: &str,
    result: &str,
    invalid_path: bool,
) -> Text<'a> {
    let mut text = if prompt.is_empty() {
        Text::from(vec![
            Line::raw("Krypper local read"),
            Line::raw("Enter a workspace-relative file path. No model connected."),
        ])
    } else {
        history.conversation(prompt, result)
    };
    if invalid_path {
        text.lines.push(Line::raw("Enter one relative file path."));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_malformed_event_is_never_success() {
        assert!(present(b"", 0).is_none());
        assert!(present(b"\x1bnot a stream\n", 0).is_none());
    }
}
