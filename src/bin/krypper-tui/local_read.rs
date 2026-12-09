//! Presentation adapter for one synchronous, caller-directed local read.

use crate::{capture::EventCapture, view::PreviewHistory};
use krypper::cli::LocalReadWorkspace;
use krypper::streaming::{JsonlEventReader, StreamEvent, TaskInvocationOutcome};
use krypper::task_lifecycle::TaskState;
use ratatui::text::{Line, Text};
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::sync::mpsc;
use std::thread;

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

pub(super) struct RunningRead(mpsc::Receiver<ReadResult>);

impl RunningRead {
    // Dropping the receiver does not join the read. No worker owns terminal
    // state; process exit never waits for a blocked filesystem operation.
    pub(super) fn start(workspace: &LocalReadWorkspace, path: &str) -> io::Result<Self> {
        LocalReadWorkspace::validate_path(path)?;
        #[cfg(test)]
        if std::env::var_os(terminal_tests::BLOCKED_CHILD).is_some() {
            return Self::spawn(|| loop {
                std::thread::park();
            });
        }
        let workspace = workspace.clone();
        let path = path.to_owned();
        Self::spawn(move || submit(&workspace, &path))
    }

    fn spawn(run: impl FnOnce() -> ReadResult + Send + 'static) -> io::Result<Self> {
        let (sender, receiver) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("krypper-local-read".into())
            .spawn(move || {
                let _ = sender.send(run());
            })?;
        Ok(Self(receiver))
    }

    pub(super) fn poll(&self) -> Option<ReadResult> {
        match self.0.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(unknown()),
        }
    }
}

fn submit(workspace: &LocalReadWorkspace, path: &str) -> ReadResult {
    let mut frames = Frames::default();
    let Ok(code) = krypper::cli::run_tui_local_read(workspace, path, &mut frames) else {
        return unknown();
    };
    present(&frames.0, code).unwrap_or_else(unknown)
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
    submit_warning: Option<&'static str>,
) -> Text<'a> {
    let mut text = if prompt.is_empty() {
        Text::from(vec![
            Line::raw("Krypper local read"),
            Line::raw("Enter a workspace-relative file path. No model connected."),
        ])
    } else {
        history.conversation(prompt, result)
    };
    if let Some(warning) = submit_warning {
        text.lines.push(Line::raw(warning));
    }
    text
}

#[cfg(test)]
mod terminal_tests;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pending_worker_does_not_block_poll_or_drop() {
        let (release, wait) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let worker = RunningRead::spawn(move || {
            if wait.recv_timeout(std::time::Duration::from_secs(3)).is_ok() {
                let _ = finished.send(());
            }
            unknown()
        })
        .unwrap();
        assert!(worker.poll().is_none());
        drop(worker);
        release.send(()).unwrap();
        done.recv_timeout(std::time::Duration::from_secs(1))
            .unwrap();
    }

    #[test]
    fn missing_or_malformed_event_is_never_success() {
        assert!(present(b"", 0).is_none());
        assert!(present(b"\x1bnot a stream\n", 0).is_none());
    }
}
