//! Presentation adapter for one caller-directed local read.

use crate::{capture::EventCapture, view::PreviewHistory};
use krypper::cli::{LocalReadCancellation, LocalReadWorkspace};
use krypper::streaming::{JsonlEventReader, StreamEvent, TaskInvocationOutcome};
use krypper::task_lifecycle::{TaskActivityKind, TaskState};
use ratatui::text::{Line, Text};
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::sync::mpsc;
use std::thread;

const OUTPUT_BUDGET: usize = 16 * 1024;
const RECORD_BUDGET: NonZeroUsize = NonZeroUsize::new(4096).unwrap();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReadActivity {
    FileRead,
    ActionFailed,
}

impl ReadActivity {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::FileRead => "[File read]",
            Self::ActionFailed => "[Action failed]",
        }
    }
}

struct Frames {
    bytes: Vec<u8>,
    activity: Option<mpsc::SyncSender<ReadActivity>>,
}

impl Write for Frames {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > OUTPUT_BUDGET.saturating_sub(self.bytes.len()) {
            return Err(io::Error::other("local read event budget exceeded"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        // The task host flushes each complete JSONL record. This pilot has at
        // most one read observation; its mailbox never grows or blocks.
        if let Some(activity) = self.activity.as_ref().and_then(|_| {
            let prefix = decode(&self.bytes)?;
            prefix
                .outcome
                .is_none()
                .then_some(prefix.activity)
                .flatten()
        }) {
            if let Some(sender) = self.activity.take() {
                let _ = sender.try_send(activity);
            }
            #[cfg(test)]
            if std::env::var_os(terminal_tests::BLOCKED_CHILD).as_deref()
                == Some(std::ffi::OsStr::new("after-activity"))
            {
                loop {
                    std::thread::park();
                }
            }
        }
        Ok(())
    }
}

pub(super) struct ReadResult {
    pub(super) text: String,
    pub(super) state: Option<TaskState>,
}

pub(super) struct RunningRead {
    result: mpsc::Receiver<ReadResult>,
    activity: mpsc::Receiver<ReadActivity>,
    cancellation: LocalReadCancellation,
}

impl RunningRead {
    // Dropping the receiver does not join the read. No worker owns terminal
    // state; process exit never waits for a blocked filesystem operation.
    pub(super) fn start(workspace: &LocalReadWorkspace, path: &str) -> io::Result<Self> {
        LocalReadWorkspace::validate_path(path)?;
        let workspace = workspace.clone();
        let path = path.to_owned();
        Self::spawn(move |activity, cancellation| submit(&workspace, &path, activity, cancellation))
    }

    fn spawn(
        run: impl FnOnce(mpsc::SyncSender<ReadActivity>, &LocalReadCancellation) -> ReadResult
            + Send
            + 'static,
    ) -> io::Result<Self> {
        let (sender, result) = mpsc::sync_channel(1);
        let (progress, activity) = mpsc::sync_channel(1);
        let cancellation = LocalReadCancellation::default();
        let worker_cancellation = cancellation.clone();
        thread::Builder::new()
            .name("krypper-local-read".into())
            .spawn(move || {
                let _ = sender.send(run(progress, &worker_cancellation));
            })?;
        Ok(Self {
            result,
            activity,
            cancellation,
        })
    }

    pub(super) fn request_cancel(&self) {
        self.cancellation.request();
    }

    pub(super) fn cancellation_requested(&self) -> bool {
        self.cancellation.requested()
    }

    pub(super) fn poll_activity(&self) -> Option<ReadActivity> {
        self.activity.try_recv().ok()
    }

    pub(super) fn poll(&self) -> Option<ReadResult> {
        match self.result.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(unknown()),
        }
    }
}

fn submit(
    workspace: &LocalReadWorkspace,
    path: &str,
    activity: mpsc::SyncSender<ReadActivity>,
    cancellation: &LocalReadCancellation,
) -> ReadResult {
    #[cfg(test)]
    if path == terminal_tests::PENDING_PATH
        && std::env::var_os(terminal_tests::BLOCKED_CHILD).as_deref()
            == Some(std::ffi::OsStr::new("cancel-before-bind"))
    {
        while !cancellation.requested() {
            std::thread::park_timeout(std::time::Duration::from_millis(10));
        }
    }
    let mut frames = Frames {
        bytes: Vec::new(),
        activity: Some(activity),
    };
    let Ok(code) =
        krypper::cli::run_tui_local_read_cancellable(workspace, path, &mut frames, cancellation)
    else {
        return unknown();
    };
    present(&frames.bytes, code).unwrap_or_else(unknown)
}

struct Observed {
    capture: EventCapture,
    activity: Option<ReadActivity>,
    outcome: Option<TaskInvocationOutcome>,
}

fn decode(frames: &[u8]) -> Option<Observed> {
    let mut reader = JsonlEventReader::new(frames, RECORD_BUDGET);
    let mut observed = Observed {
        capture: EventCapture::live(),
        activity: None,
        outcome: None,
    };
    while let Some(event) = reader.next_event().ok()? {
        match &event.event {
            StreamEvent::TaskOutcome { outcome, .. } => observed.outcome = Some(*outcome),
            StreamEvent::TaskActivityRecorded { kind, .. } => {
                let activity = match kind {
                    TaskActivityKind::FileRead => Some(ReadActivity::FileRead),
                    TaskActivityKind::ActionFailed => Some(ReadActivity::ActionFailed),
                    _ => None,
                };
                observed.activity = observed.activity.or(activity);
            }
            StreamEvent::TaskLifecycleChanged { .. }
            | StreamEvent::ActivityPositionUpdated { .. } => {}
            _ => return None,
        }
        observed.capture.apply(event).ok()?;
    }
    Some(observed)
}

fn present(frames: &[u8], code: i32) -> Option<ReadResult> {
    let observed = decode(frames)?;
    let state = match (observed.outcome?, code) {
        (TaskInvocationOutcome::Succeeded, 0) => TaskState::Succeeded,
        (TaskInvocationOutcome::Failed, 1) => TaskState::Failed,
        (TaskInvocationOutcome::Cancelled, 130) => TaskState::Cancelled,
        _ => return None,
    };
    let text = match (observed.capture.display_text(), state) {
        (Some(text), _) => text,
        (None, TaskState::Cancelled) => "",
        (None, _) => return None,
    };
    Some(ReadResult {
        state: Some(state),
        text: text.trim_end().to_owned(),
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
        let worker = RunningRead::spawn(move |_, _| {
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
    fn activity_requires_a_complete_record_and_cannot_be_a_final_result() {
        use krypper::streaming::StreamEnvelope;
        let task = uuid::Uuid::new_v4().to_string();
        let turn = uuid::Uuid::new_v4().to_string();
        for kind in [TaskActivityKind::FileRead, TaskActivityKind::ActionFailed] {
            let (sender, receiver) = mpsc::sync_channel(1);
            let mut frames = Frames {
                bytes: Vec::new(),
                activity: Some(sender),
            };
            let event = StreamEnvelope {
                version: 1,
                sequence: 1,
                event: StreamEvent::TaskActivityRecorded {
                    task_id: task.clone(),
                    turn_id: turn.clone(),
                    activity_position: 1,
                    kind,
                    tool_call_id: None,
                },
            };
            frames
                .write_all(&serde_json::to_vec(&event).unwrap())
                .unwrap();
            frames.flush().unwrap();
            assert_eq!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty));
            frames.write_all(b"\n").unwrap();
            frames.flush().unwrap();
            let activity = if kind == TaskActivityKind::FileRead {
                ReadActivity::FileRead
            } else {
                ReadActivity::ActionFailed
            };
            assert_eq!(receiver.try_recv(), Ok(activity));
            assert!(present(&frames.bytes, 0).is_none());
        }
    }

    #[test]
    fn only_cancelled_outcome_may_finish_without_activity_text() {
        use krypper::streaming::StreamEnvelope;
        let frame = |outcome| {
            let event = StreamEnvelope {
                version: 1,
                sequence: 1,
                event: StreamEvent::TaskOutcome {
                    task_id: uuid::Uuid::new_v4().to_string(),
                    turn_id: uuid::Uuid::new_v4().to_string(),
                    outcome,
                },
            };
            let mut bytes = serde_json::to_vec(&event).unwrap();
            bytes.push(b'\n');
            bytes
        };
        let cancelled = frame(TaskInvocationOutcome::Cancelled);
        assert_eq!(
            present(&cancelled, 130).unwrap().state,
            Some(TaskState::Cancelled)
        );
        assert!(present(&cancelled, 0).is_none());
        assert!(present(&frame(TaskInvocationOutcome::Succeeded), 0).is_none());
        assert!(present(&frame(TaskInvocationOutcome::Failed), 1).is_none());
    }

    #[test]
    fn missing_or_malformed_event_is_never_success() {
        assert!(present(b"", 0).is_none());
        assert!(present(b"\x1bnot a stream\n", 0).is_none());
    }
}
