//! Presentation adapter for one caller-directed local read.

use crate::{capture::EventCapture, view::PreviewHistory};
use ratatui::text::{Line, Text};
use rejentt::cli::{LocalReadCancellation, LocalReadWorkspace};
use rejentt::streaming::{
    JsonlEventReader, StreamEvent, TaskInvocationOutcome, TaskLifecycleTransition,
};
use rejentt::task_lifecycle::{TaskActivityKind, TaskState};
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReadProgress {
    Started,
    Activity(ReadActivity),
}

struct Frames {
    bytes: Vec<u8>,
    progress: mpsc::SyncSender<ReadProgress>,
    sent_started: bool,
    sent_activity: bool,
    #[cfg(test)]
    release_path: Option<String>,
}

impl Frames {
    fn new(progress: mpsc::SyncSender<ReadProgress>) -> Self {
        Self {
            bytes: Vec::new(),
            progress,
            sent_started: false,
            sent_activity: false,
            #[cfg(test)]
            release_path: None,
        }
    }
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
        // The host flushes complete JSONL records. Each invocation can
        // deliver at most one running transition and one activity to the UI.
        if self.sent_started && self.sent_activity {
            return Ok(());
        }
        let Some(prefix) = decode(&self.bytes).filter(|prefix| prefix.outcome.is_none()) else {
            return Ok(());
        };
        if prefix.started && !self.sent_started {
            self.sent_started = true;
            let _ = self.progress.try_send(ReadProgress::Started);
        }
        if let Some(activity) = prefix.activity.filter(|_| !self.sent_activity) {
            self.sent_activity = true;
            let _ = self.progress.try_send(ReadProgress::Activity(activity));
            #[cfg(test)]
            if let Some(path) = &self.release_path {
                let deadline = Instant::now() + Duration::from_secs(12);
                while !std::path::Path::new(path).exists() {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "test release timed out",
                        ));
                    }
                    thread::sleep(Duration::from_millis(10));
                }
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

const PULSE_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Default)]
pub(super) struct WorkingPulse {
    frame: Option<(Instant, bool)>,
}

impl WorkingPulse {
    // Use the existing local worker poll. An inactive pulse schedules nothing,
    // and delayed polls advance at most one frame instead of replaying ticks.
    pub(super) fn update(&mut self, now: Instant, active: bool) -> bool {
        if !active {
            return self.frame.take().is_some();
        }
        match self.frame {
            Some((due, _)) if now < due => false,
            frame => {
                let bright = frame.is_none_or(|(_, bright)| !bright);
                self.frame = Some((now + PULSE_INTERVAL, bright));
                true
            }
        }
    }

    pub(super) fn bright(&self) -> Option<bool> {
        self.frame.map(|(_, bright)| bright)
    }
}

pub(super) struct ReadResult {
    pub(super) text: String,
    pub(super) state: Option<TaskState>,
}

pub(super) enum LocalTask {
    Read(LocalReadWorkspace),
    #[cfg(test)]
    ModelFixture(LocalReadWorkspace),
}

impl LocalTask {
    pub(super) fn start(&self, draft: &str) -> io::Result<RunningRead> {
        match self {
            Self::Read(workspace) => RunningRead::start(workspace, draft),
            #[cfg(test)]
            Self::ModelFixture(workspace) => {
                let workspace = workspace.clone();
                let goal = draft.to_owned();
                RunningRead::spawn(move |progress, cancellation| {
                    let mut frames = Frames::new(progress);
                    let code = match rejentt::cli::run_tui_local_model_read_only(
                        &workspace,
                        "fixture-model",
                        &goal,
                        &mut frames,
                        cancellation,
                    ) {
                        Ok(code) => code,
                        Err(error) => {
                            // Show a fixed policy explanation, never raw provider errors
                            // or a synthesized TaskSession terminal outcome.
                            if matches!(
                                error
                                    .get_ref()
                                    .and_then(|cause| cause
                                        .downcast_ref::<rejentt::agent_loop::GoalTurnError>()),
                                Some(rejentt::agent_loop::GoalTurnError::PermissionDenied { .. })
                            ) {
                                return ReadResult {
                                    text: "Read-only pilot refused an action.".into(),
                                    state: None,
                                };
                            }
                            return unknown();
                        }
                    };
                    present_with_empty_result(&frames.bytes, code, true).unwrap_or_else(unknown)
                })
            }
        }
    }

    pub(super) fn composer_mode(&self) -> super::view::ComposerMode {
        match self {
            Self::Read(_) => super::view::ComposerMode::LocalRead,
            #[cfg(test)]
            Self::ModelFixture(_) => super::view::ComposerMode::LocalModel,
        }
    }

    pub(super) fn is_model(&self) -> bool {
        match self {
            Self::Read(_) => false,
            #[cfg(test)]
            Self::ModelFixture(_) => true,
        }
    }
}

pub(super) struct RunningRead {
    result: mpsc::Receiver<ReadResult>,
    progress: mpsc::Receiver<ReadProgress>,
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
        run: impl FnOnce(mpsc::SyncSender<ReadProgress>, &LocalReadCancellation) -> ReadResult
            + Send
            + 'static,
    ) -> io::Result<Self> {
        let (sender, result) = mpsc::sync_channel(1);
        let (updates, progress) = mpsc::sync_channel(2);
        let cancellation = LocalReadCancellation::default();
        let worker_cancellation = cancellation.clone();
        thread::Builder::new()
            .name("rejentt-local-read".into())
            .spawn(move || {
                let _ = sender.send(run(updates, &worker_cancellation));
            })?;
        Ok(Self {
            result,
            progress,
            cancellation,
        })
    }

    pub(super) fn request_cancel(&self) {
        self.cancellation.request();
    }

    pub(super) fn cancellation_requested(&self) -> bool {
        self.cancellation.requested()
    }

    pub(super) fn poll_progress(&self) -> Option<ReadProgress> {
        self.progress.try_recv().ok()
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
    progress: mpsc::SyncSender<ReadProgress>,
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
    let mut frames = Frames::new(progress);
    #[cfg(test)]
    {
        if std::env::var_os(terminal_tests::BLOCKED_CHILD).as_deref()
            == Some(std::ffi::OsStr::new("release-after-activity"))
        {
            frames.release_path = terminal_tests::release_path(path);
        }
    }
    let Ok(code) =
        rejentt::cli::run_tui_local_read_cancellable(workspace, path, &mut frames, cancellation)
    else {
        return unknown();
    };
    present(&frames.bytes, code).unwrap_or_else(unknown)
}

struct Observed {
    capture: EventCapture,
    started: bool,
    activity: Option<ReadActivity>,
    outcome: Option<TaskInvocationOutcome>,
}

fn decode(frames: &[u8]) -> Option<Observed> {
    let mut reader = JsonlEventReader::new(frames, RECORD_BUDGET);
    let mut observed = Observed {
        capture: EventCapture::live(),
        started: false,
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
            StreamEvent::TaskLifecycleChanged {
                transition:
                    TaskLifecycleTransition::Task {
                        from: TaskState::Pending,
                        to: TaskState::Running,
                    },
                ..
            } => observed.started = true,
            StreamEvent::TurnStarted { .. } => observed.started = true,
            StreamEvent::TaskLifecycleChanged { .. }
            | StreamEvent::ActivityPositionUpdated { .. } => {}
            _ => return None,
        }
        observed.capture.apply(event).ok()?;
    }
    Some(observed)
}

fn present(frames: &[u8], code: i32) -> Option<ReadResult> {
    present_with_empty_result(frames, code, false)
}

fn present_with_empty_result(frames: &[u8], code: i32, allow_empty: bool) -> Option<ReadResult> {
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
        (None, TaskState::Succeeded) if allow_empty => "Local model task finished.",
        (None, TaskState::Failed) if allow_empty => "Local model task failed.",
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
            Line::raw("Rejentt local read"),
            Line::raw("Enter a workspace-relative file path. No model connected."),
        ])
    } else {
        history.conversation(prompt, result)
    };
    if let Some(warning) = submit_warning {
        text.lines.push(Line::raw(warning));
    } else if prompt.is_empty() {
        text.lines.push(Line::raw("Commands: Ctrl+P or /help"));
    }
    text
}

#[cfg(test)]
mod terminal_tests;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_read_history_reports_eviction_without_preview_wording() {
        let mut history = PreviewHistory::default();
        for index in 0..8 {
            history.record(
                &format!("local-{index}.txt"),
                ReadActivity::FileRead.label(),
                TaskState::Succeeded,
            );
        }
        let display = conversation(
            &history,
            "current.txt",
            ReadActivity::FileRead.label(),
            None,
        )
        .lines
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
        assert_eq!(display[0], "[Earlier turns omitted]");
        assert_eq!(display[1], "You: local-1.txt");
        assert!(!display.iter().any(|line| line.contains("local-0.txt")));
        assert!(display.iter().any(|line| line == "You: current.txt"));
    }

    #[test]
    fn working_pulse_only_requests_bounded_updates_while_running() {
        let mut pulse = WorkingPulse::default();
        let start = Instant::now();
        assert!(!pulse.update(start, false));
        assert_eq!(pulse.bright(), None);
        assert!(pulse.update(start, true));
        assert_eq!(pulse.bright(), Some(true));
        assert!(!pulse.update(start + PULSE_INTERVAL - Duration::from_millis(1), true));
        let later = start + PULSE_INTERVAL * 9;
        assert!(pulse.update(later, true));
        assert_eq!(pulse.bright(), Some(false));
        assert!(!pulse.update(later, true));
        assert!(pulse.update(later, false));
        assert_eq!(pulse.bright(), None);
        assert!(!pulse.update(later + PULSE_INTERVAL, false));
        assert!(pulse.update(later + PULSE_INTERVAL, true));
        assert_eq!(pulse.bright(), Some(true));
    }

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
        use rejentt::streaming::StreamEnvelope;
        let task = uuid::Uuid::new_v4().to_string();
        let turn = uuid::Uuid::new_v4().to_string();
        for kind in [TaskActivityKind::FileRead, TaskActivityKind::ActionFailed] {
            let (sender, receiver) = mpsc::sync_channel(1);
            let mut frames = Frames::new(sender);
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
            assert_eq!(receiver.try_recv(), Ok(ReadProgress::Activity(activity)));
            assert!(present(&frames.bytes, 0).is_none());
        }
    }

    #[test]
    fn running_observation_requires_the_complete_host_transition_and_emits_once() {
        use rejentt::streaming::StreamEnvelope;
        let (sender, receiver) = mpsc::sync_channel(2);
        let mut frames = Frames::new(sender);
        let task = uuid::Uuid::new_v4().to_string();
        let running = StreamEnvelope {
            version: 1,
            sequence: 1,
            event: StreamEvent::TaskLifecycleChanged {
                task_id: task,
                history_position: 1,
                transition: TaskLifecycleTransition::Task {
                    from: TaskState::Pending,
                    to: TaskState::Running,
                },
            },
        };
        frames
            .write_all(&serde_json::to_vec(&running).unwrap())
            .unwrap();
        frames.flush().unwrap();
        assert_eq!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty));
        frames.write_all(b"\n").unwrap();
        frames.flush().unwrap();
        assert_eq!(receiver.try_recv(), Ok(ReadProgress::Started));
        frames.flush().unwrap();
        assert_eq!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty));
        assert!(present(&frames.bytes, 0).is_none());
    }

    #[test]
    fn only_cancelled_outcome_may_finish_without_activity_text() {
        use rejentt::streaming::StreamEnvelope;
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
