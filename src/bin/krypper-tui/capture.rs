//! Read-only presentation of one explicitly selected, recorded event stream.

use krypper::streaming::TaskInvocationOutcome;
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
use krypper::streaming::{JsonlEventReader, StreamEnvelope, StreamEvent, TaskLifecycleTransition};
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
use krypper::task_lifecycle::{TaskActivityKind, TaskState};
use std::io;
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
use std::num::NonZeroUsize;
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
use std::ops::Range;
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
use uuid::Uuid;

#[cfg(any(test, target_os = "linux", target_os = "macos"))]
const MAX_CAPTURE_BYTES: usize = 256 * 1024;
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
const MAX_EVENTS: u64 = 1024;
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
const MAX_TEXT_BYTES: usize = 4096;

/// Text for the same read-only state at normal and narrow terminal widths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct EventStatus {
    full: &'static str,
    compact: &'static str,
    narrow_marker: &'static str,
    token_report: Option<TokenReport>,
    compact_usage_label: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TokenReport {
    input: Option<u64>,
    output: Option<u64>,
    total: Option<u64>,
}

impl EventStatus {
    pub(super) const fn new(full: &'static str, compact: &'static str) -> Self {
        Self {
            full,
            compact,
            narrow_marker: "",
            token_report: None,
            compact_usage_label: false,
        }
    }

    const fn incomplete_capture() -> Self {
        Self {
            narrow_marker: "!",
            ..Self::new("Incomplete capture: no outcome recorded", "Incomplete")
        }
    }

    pub(super) fn label(self, width: u16) -> &'static str {
        let width = usize::from(width);
        if self.full.len() <= width {
            self.full
        } else if self.compact.len() <= width {
            self.compact
        } else if self.narrow_marker.len() <= width {
            self.narrow_marker
        } else {
            ""
        }
    }

    pub(super) fn label_and_usage(self, width: u16) -> (&'static str, Option<String>) {
        let label = self.label(width);
        let preferred = (label == self.full || (self.compact_usage_label && label == self.compact))
            .then(|| self.usage_suffix(label, width))
            .flatten()
            .map(|suffix| (label, Some(suffix)));
        // Keep the status meaningful even when a shorter label makes room
        // for counts; do not replace the outcome or the narrow marker.
        preferred
            .or_else(|| {
                (self.compact_usage_label && label == self.full && self.compact != label)
                    .then(|| self.usage_suffix(self.compact, width))
                    .flatten()
                    .map(|suffix| (self.compact, Some(suffix)))
            })
            .unwrap_or((label, None))
    }

    fn usage_suffix(self, label: &str, width: u16) -> Option<String> {
        let usage = self.token_report?;
        if label.is_empty() || label.len() > usize::from(width) {
            return None;
        }
        for (prefix, labels) in [
            (" | Last token report:", [" in ", " out ", " total "]),
            (" | Last", [" I:", " O:", " T:"]),
        ] {
            let mut suffix = String::from(prefix);
            for (label, value) in labels
                .into_iter()
                .zip([usage.input, usage.output, usage.total])
            {
                if let Some(value) = value {
                    use std::fmt::Write as _;
                    let _ = write!(suffix, "{label}{value}");
                }
            }
            if label.len() + suffix.len() <= usize::from(width) {
                return Some(suffix);
            }
        }
        None
    }
}

#[derive(Default)]
pub(super) struct EventCapture {
    text: String,
    normalized_tab_offsets: Vec<usize>,
    outcome: Option<TaskInvocationOutcome>,
    recovered_incomplete_tail: bool,
    token_report: Option<TokenReport>,
    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    task: Option<Uuid>,
    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    is_live: bool,
    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    active_usage_turn: Option<Uuid>,
    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    last_usage_decision: Option<u64>,
    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    reply_bytes: usize,
    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    reply_truncated: bool,
    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    after_activity: bool,
    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    last_text_item: Option<String>,
    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    reply_ranges: Vec<Range<usize>>,
    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    last_activity: Option<EventStatus>,
    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    last_visible_activity_turn: Option<Uuid>,
    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    reported_task_state: Option<TaskState>,
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn unsupported_capture_view() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "event capture view is available only on Linux and macOS",
    )
}

impl EventCapture {
    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    pub(super) fn live() -> Self {
        Self {
            is_live: true,
            ..Self::default()
        }
    }

    pub(super) fn from_fd(fd: i32, recover_tail: bool) -> io::Result<Self> {
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (fd, recover_tail);
            Err(unsupported_capture_view())
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            use std::os::unix::fs::FileExt;

            let (file, flags) = duplicate_input(fd)?;
            if !file.metadata()?.is_file() {
                return Err(invalid("event capture must be a regular file"));
            }
            if flags & libc::O_ACCMODE != libc::O_RDONLY {
                return Err(invalid("capture descriptor must be read-only"));
            }

            // Positional reads do not advance the offset in the caller's handle.
            let mut bytes = Vec::new();
            let mut chunk = [0_u8; 8192];
            while bytes.len() <= MAX_CAPTURE_BYTES {
                let limit = chunk.len().min(MAX_CAPTURE_BYTES + 1 - bytes.len());
                match file.read_at(&mut chunk[..limit], bytes.len() as u64) {
                    Ok(0) => break,
                    Ok(count) => bytes.extend_from_slice(&chunk[..count]),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => return Err(invalid("could not read event capture descriptor")),
                }
            }
            if recover_tail {
                Self::decode_recovering_tail(&bytes)
            } else {
                Self::decode(&bytes)
            }
        }
    }

    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    fn decode(bytes: &[u8]) -> io::Result<Self> {
        if bytes.is_empty() || bytes.len() > MAX_CAPTURE_BYTES {
            return Err(invalid("invalid event capture size"));
        }
        let budget = NonZeroUsize::new(MAX_CAPTURE_BYTES).unwrap_or(NonZeroUsize::MIN);
        let mut reader = JsonlEventReader::new(bytes, budget);
        let mut capture = Self::default();
        while let Some(envelope) = reader
            .next_event()
            .map_err(|error| invalid(error.to_string()))?
        {
            capture.apply(envelope)?;
        }
        Ok(capture)
    }

    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    fn decode_recovering_tail(bytes: &[u8]) -> io::Result<Self> {
        if bytes.is_empty() || bytes.len() > MAX_CAPTURE_BYTES || bytes.ends_with(b"\n") {
            return Self::decode(bytes);
        }
        // Accept only a wholly validated prefix. The trailing bytes are not
        // a frame, even if they happen to parse as JSON without a delimiter.
        let prefix_end = bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .ok_or_else(|| invalid("event capture has no complete record to recover"))?;
        let mut capture = Self::decode(&bytes[..=prefix_end])?;
        if capture.outcome.is_some() {
            return Err(invalid("incomplete event after the recorded outcome"));
        }
        capture.recovered_incomplete_tail = true;
        Ok(capture)
    }

    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    pub(super) fn apply(&mut self, envelope: StreamEnvelope) -> io::Result<()> {
        if envelope.sequence > MAX_EVENTS || self.outcome.is_some() {
            return Err(invalid("too many events or events after the outcome"));
        }
        match envelope.event {
            StreamEvent::TextDelta { item_id, text } => {
                if text.is_empty() {
                    return Ok(());
                }
                let separator = self
                    .last_text_item
                    .as_ref()
                    .is_some_and(|id| id != &item_id);
                let reply_bytes = self
                    .reply_bytes
                    .saturating_add(text.len())
                    .saturating_add(usize::from(separator));
                // Validate even text that will not be displayed.
                if text
                    .chars()
                    .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\t'))
                {
                    return Err(invalid("unsafe or oversized event capture text"));
                }
                if self.reply_truncated {
                    return Ok(());
                }
                if reply_bytes > MAX_TEXT_BYTES {
                    if !self.is_live {
                        return Err(invalid("unsafe or oversized event capture text"));
                    }
                    // Keep the whole rendered prefix and don't split a new
                    // fragment. Still accept bounded activity and outcomes.
                    self.append_label("[More text omitted]\n");
                    self.reply_truncated = true;
                    return Ok(());
                }
                self.reply_bytes = reply_bytes;
                if separator && !self.after_activity {
                    self.text.push('\n');
                }
                let start = self.text.len();
                let continues_reply = !separator && !self.after_activity;
                self.after_activity = false;
                self.last_text_item = Some(item_id);
                // A tab becomes one ASCII space for display. Keep its byte
                // offset so that rendering does not mistake it for indentation
                // written as spaces. Offsets are sorted and bounded by reply bytes.
                self.normalized_tab_offsets
                    .extend(text.match_indices('\t').map(|(offset, _)| start + offset));
                self.text
                    .extend(text.chars().map(|ch| if ch == '\t' { ' ' } else { ch }));
                let end = self.text.len();
                // One range per contiguous text item or visible boundary,
                // never more ranges than the bounded input event count.
                match self.reply_ranges.last_mut() {
                    Some(range) if continues_reply && range.end == start => range.end = end,
                    _ => self.reply_ranges.push(start..end),
                }
            }
            StreamEvent::TaskOutcome {
                task_id,
                turn_id,
                outcome,
            } => {
                bind_task(&mut self.task, &task_id)?;
                if self.is_live && self.active_usage_turn != Uuid::parse_str(&turn_id).ok() {
                    self.token_report = None;
                }
                self.outcome = Some(outcome);
            }
            StreamEvent::TaskActivityRecorded {
                task_id,
                turn_id,
                kind,
                ..
            } => {
                bind_task(&mut self.task, &task_id)?;
                let live_activity_turn = if self.is_live {
                    Uuid::parse_str(&turn_id).ok()
                } else {
                    None
                };
                if let (Some(active), Some(observed)) = (self.active_usage_turn, live_activity_turn)
                {
                    if active != observed {
                        // Activity can reveal a missed boundary, but cannot
                        // establish the start needed for that turn's report.
                        self.active_usage_turn = None;
                        self.last_usage_decision = None;
                        self.token_report = None;
                    }
                }
                // Only use fixed labels for authoritative metadata. Never show a
                // path, argument, tool-call identifier, or raw process output.
                let label = match kind {
                    TaskActivityKind::FileRead | TaskActivityKind::FileRangeRead => {
                        Some("[File read]\n")
                    }
                    TaskActivityKind::DirectoryCreated => Some("[Directory created]\n"),
                    TaskActivityKind::DirectoryListed => Some("[Directory listed]\n"),
                    TaskActivityKind::FileCreated => Some("[File created]\n"),
                    TaskActivityKind::TextReplaced => Some("[Text replaced]\n"),
                    TaskActivityKind::ProcessFinished
                    | TaskActivityKind::OfflineReadOnlyExecFinished => Some("[Process finished]\n"),
                    TaskActivityKind::OfflineCargoTestFinished => Some("[Cargo test finished]\n"),
                    TaskActivityKind::TextSearched | TaskActivityKind::TreeTextSearched => {
                        Some("[Text search]\n")
                    }
                    TaskActivityKind::ActionFailed => Some("[Action failed]\n"),
                    TaskActivityKind::BudgetExhausted => Some("[Action budget exhausted]\n"),
                    _ => None,
                };
                if let Some(label) = label.filter(|_| self.is_live) {
                    // A turn divider describes a visible activity boundary,
                    // not the start, completion or outcome of an invocation.
                    if let Some(turn) = live_activity_turn {
                        if self
                            .last_visible_activity_turn
                            .replace(turn)
                            .is_some_and(|old| old != turn)
                        {
                            self.append_label("[Turn changed]\n");
                        }
                    }
                    // At most two fixed labels per bounded event, without
                    // consuming the reply-text allowance or exposing IDs.
                    self.append_label(label);
                }
                let generic = EventStatus::new("Activity received", "Activity");
                self.last_activity = Some(match kind {
                    TaskActivityKind::FileRead | TaskActivityKind::FileRangeRead => {
                        EventStatus::new("Activity: file read", "File read")
                    }
                    TaskActivityKind::OfflineCargoTestFinished if self.is_live => {
                        EventStatus::new("Activity: Cargo test finished", "Test ended")
                    }
                    TaskActivityKind::ActionFailed if self.is_live => {
                        EventStatus::new("Activity: action failed", "Action error")
                    }
                    TaskActivityKind::BudgetExhausted if self.is_live => {
                        EventStatus::new("Activity: action budget exhausted", "Budget limit")
                    }
                    // A continuation marker can arrive in the same batch as
                    // the action it followed; do not replace that action label.
                    TaskActivityKind::Continued => self.last_activity.unwrap_or(generic),
                    _ => generic,
                });
            }
            StreamEvent::TaskLifecycleChanged {
                task_id,
                transition,
                ..
            } => {
                bind_task(&mut self.task, &task_id)?;
                if let TaskLifecycleTransition::Task { to, .. } = transition {
                    self.reported_task_state = Some(to);
                }
            }
            StreamEvent::TurnStarted { task_id, turn_id } => {
                bind_task(&mut self.task, &task_id)?;
                if self.is_live {
                    self.reported_task_state.get_or_insert(TaskState::Running);
                    let turn = Uuid::parse_str(&turn_id).ok();
                    if self.active_usage_turn != turn {
                        self.active_usage_turn = turn;
                        self.last_usage_decision = None;
                        self.token_report = None;
                    }
                }
            }
            StreamEvent::TaskModelUsageFinal {
                task_id,
                turn_id,
                decision,
                attempt,
                prompt_tokens,
                completion_tokens,
                total_tokens,
                ..
            } => {
                bind_task(&mut self.task, &task_id)?;
                // The live pipe can start mid-turn. Do not label a report
                // current without a matching start, or replace it with replay.
                let fresh_live_report = self.is_live
                    && self
                        .active_usage_turn
                        .is_some_and(|active| Uuid::parse_str(&turn_id).ok() == Some(active))
                    && attempt == 1
                    && self.last_usage_decision.is_none_or(|last| decision > last);
                if fresh_live_report {
                    self.last_usage_decision = Some(decision);
                }
                if !self.is_live || fresh_live_report {
                    // Replace the entire report. Never fill missing counts from
                    // an earlier turn, infer a total or add cached subsets.
                    self.token_report = [prompt_tokens, completion_tokens, total_tokens]
                        .iter()
                        .any(Option::is_some)
                        .then_some(TokenReport {
                            input: prompt_tokens,
                            output: completion_tokens,
                            total: total_tokens,
                        });
                }
            }
            StreamEvent::TurnCompleted { task_id, .. }
            | StreamEvent::ProcessOutputDelta { task_id, .. }
            | StreamEvent::ActivityPositionUpdated { task_id, .. } => {
                bind_task(&mut self.task, &task_id)?;
            }
            // No raw tool, process, diagnostic or approval data is shown.
            _ => {}
        }
        Ok(())
    }

    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    fn append_label(&mut self, label: &str) {
        if !self.text.is_empty() && !self.text.ends_with('\n') {
            self.text.push('\n');
        }
        self.text.push_str(label);
        self.after_activity = true;
    }

    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    pub(super) fn live_status(&self, ended: bool) -> EventStatus {
        let mut status = match self.outcome {
            Some(TaskInvocationOutcome::Paused) => EventStatus::new("Outcome: paused", "Paused"),
            Some(TaskInvocationOutcome::Succeeded) => {
                EventStatus::new("Outcome: succeeded", "Succeeded")
            }
            Some(TaskInvocationOutcome::Failed) => EventStatus::new("Outcome: failed", "Failed"),
            Some(TaskInvocationOutcome::Cancelled) => {
                EventStatus::new("Outcome: cancelled", "Cancelled")
            }
            None if ended => EventStatus::new("Stream ended; outcome unknown", "Unknown"),
            None => match self.reported_task_state {
                // A lifecycle state does not tell us how this invocation ended.
                Some(TaskState::Succeeded | TaskState::Failed | TaskState::Cancelled) => {
                    EventStatus::new("Awaiting task outcome", "Awaiting")
                }
                Some(TaskState::Running) => self
                    .last_activity
                    .unwrap_or(EventStatus::new("Task running", "Running")),
                _ => self
                    .last_activity
                    .unwrap_or(EventStatus::new("Waiting for task activity", "Waiting")),
            },
        };
        if !ended || self.outcome.is_some() {
            status.token_report = self.token_report;
            status.compact_usage_label = true;
        }
        status
    }

    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    pub(super) fn reply_ranges(&self) -> &[Range<usize>] {
        &self.reply_ranges
    }

    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    pub(super) fn live_reply_finished(&self, stream_ended: bool) -> bool {
        stream_ended || self.outcome.is_some()
    }

    pub(super) fn normalized_tab_offsets(&self) -> &[usize] {
        &self.normalized_tab_offsets
    }

    pub(super) fn text(&self) -> &str {
        self.display_text().unwrap_or("No reply text recorded.")
    }

    pub(super) fn display_text(&self) -> Option<&str> {
        (!self.text.is_empty()).then_some(self.text.as_str())
    }

    pub(super) fn recorded_status(&self) -> EventStatus {
        if self.recovered_incomplete_tail {
            return EventStatus::incomplete_capture();
        }
        let mut status = match self.outcome {
            Some(TaskInvocationOutcome::Paused) => {
                EventStatus::new("Recorded outcome: paused", "Paused")
            }
            Some(TaskInvocationOutcome::Succeeded) => {
                EventStatus::new("Recorded outcome: succeeded", "Succeeded")
            }
            Some(TaskInvocationOutcome::Failed) => {
                EventStatus::new("Recorded outcome: failed", "Failed")
            }
            Some(TaskInvocationOutcome::Cancelled) => {
                EventStatus::new("Recorded outcome: cancelled", "Cancelled")
            }
            None => EventStatus::new("No outcome recorded", "Unknown"),
        };
        status.token_report = self.token_report;
        status
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn duplicate_input(fd: i32) -> io::Result<(std::fs::File, i32)> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    // Duplicate the caller's already-open handle, never an input path.
    // SAFETY: F_DUPFD_CLOEXEC takes only integer arguments and returns a new
    // owned descriptor on success.
    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if copy < 0 {
        return Err(invalid("capture descriptor is not open"));
    }
    // SAFETY: fcntl freshly allocated this descriptor above.
    let file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(copy) });
    // SAFETY: F_GETFL checks an owned FD and takes no pointer arguments.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        return Err(invalid("cannot read descriptor access flags"));
    }
    Ok((file, flags))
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
    fn live_lifecycle_status_does_not_infer_an_outcome() {
        let task = Uuid::new_v4();
        let transition = |history_position, from, to| StreamEvent::TaskLifecycleChanged {
            task_id: task.to_string(),
            history_position,
            transition: TaskLifecycleTransition::Task { from, to },
        };
        let start = transition(1, TaskState::Pending, TaskState::Running);
        let finish = transition(2, TaskState::Running, TaskState::Succeeded);
        let view = EventCapture::decode(&encode([start.clone()])).unwrap();
        assert_eq!(view.live_status(false).label(32), "Task running");
        let view = EventCapture::decode(&encode([start, finish])).unwrap();
        assert_eq!(view.live_status(false).label(32), "Awaiting task outcome");
        assert_eq!(
            view.live_status(true).label(32),
            "Stream ended; outcome unknown"
        );
        assert_eq!(view.recorded_status().label(32), "No outcome recorded");
    }

    #[test]
    fn recorded_usage_keeps_only_the_last_report_and_never_implies_an_outcome() {
        let id = Uuid::new_v4();
        let usage = StreamEvent::TaskModelUsageFinal {
            task_id: id.to_string(),
            turn_id: Uuid::new_v4().to_string(),
            decision: 1,
            attempt: 1,
            provider: "groq".into(),
            model: "fixture-model".into(),
            prompt_tokens: Some(42),
            completion_tokens: None,
            total_tokens: None,
            cached_prompt_tokens: None,
            reasoning_completion_tokens: None,
        };
        let view = EventCapture::decode(&encode([usage.clone()])).unwrap();
        let status = view.recorded_status();
        assert_eq!(
            status.label_and_usage(46).1,
            Some(" | Last token report: in 42".into())
        );
        assert_eq!(
            status.label_and_usage(45).1.as_deref(),
            Some(" | Last I:42")
        );
        assert_eq!(
            status.label_and_usage(31).1.as_deref(),
            Some(" | Last I:42")
        );
        assert_eq!(status.label_and_usage(30).1, None);
        let mut later = usage.clone();
        if let StreamEvent::TaskModelUsageFinal {
            turn_id,
            decision,
            prompt_tokens,
            completion_tokens,
            cached_prompt_tokens,
            ..
        } = &mut later
        {
            *turn_id = Uuid::new_v4().to_string();
            *decision = 2;
            *prompt_tokens = None;
            *completion_tokens = Some(0);
            *cached_prompt_tokens = Some(99);
        }
        let valid = encode([usage.clone(), later.clone()]);
        let newest = EventCapture::decode(&valid).unwrap();
        assert_eq!(
            newest.recorded_status().label_and_usage(80).1,
            Some(" | Last token report: out 0".into())
        );
        let mut damaged = valid;
        damaged.extend_from_slice(b"{");
        let recovered = EventCapture::decode_recovering_tail(&damaged).unwrap();
        assert_eq!(recovered.recorded_status().label(9), "!");
        assert_eq!(recovered.recorded_status().label_and_usage(80).1, None);
        if let StreamEvent::TaskModelUsageFinal {
            completion_tokens, ..
        } = &mut later
        {
            *completion_tokens = None;
        }
        assert_eq!(
            EventCapture::decode(&encode([usage.clone(), later]))
                .unwrap()
                .recorded_status()
                .label_and_usage(80)
                .1,
            None
        );
        let mut live = EventCapture::live();
        live.apply(StreamEnvelope {
            version: 1,
            sequence: 1,
            event: usage.clone(),
        })
        .unwrap();
        assert_eq!(live.live_status(false).label_and_usage(80).1, None);
        assert!(view.display_text().is_none());
        assert_eq!(view.recorded_status().label(32), "No outcome recorded");
        assert!(EventCapture::decode(&encode([usage, outcome(Uuid::new_v4())])).is_err());
    }

    #[test]
    fn compact_token_report_is_exact_and_either_fits_in_full_or_disappears() {
        let mut status = EventStatus::new("Task running", "Running");
        status.token_report = Some(TokenReport {
            input: Some(18),
            output: Some(0),
            total: Some(18),
        });
        assert_eq!(
            status.label_and_usage(33).1.as_deref(),
            Some(" | Last I:18 O:0 T:18")
        );
        assert_eq!(status.label_and_usage(32), ("Task running", None));
        status.compact_usage_label = true;
        assert_eq!(
            status.label_and_usage(32),
            ("Running", Some(" | Last I:18 O:0 T:18".into()))
        );
        assert_eq!(status.label_and_usage(16), ("Task running", None));
        assert_eq!(status.label(9), "Running");
        assert_eq!(status.label_and_usage(9).1, None);
        status.token_report = Some(TokenReport {
            input: None,
            output: Some(0),
            total: Some(u64::MAX),
        });
        assert_eq!(
            status.label_and_usage(47).1.as_deref(),
            Some(" | Last O:0 T:18446744073709551615")
        );
        assert_eq!(
            status.label_and_usage(45),
            ("Running", Some(" | Last O:0 T:18446744073709551615".into()))
        );
        assert_eq!(status.label_and_usage(30), ("Task running", None));
    }

    #[test]
    fn live_usage_needs_current_turn_and_ignores_stale_or_duplicate_decisions() {
        let task = Uuid::new_v4();
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let report = |turn: Uuid, decision, attempt, output| StreamEvent::TaskModelUsageFinal {
            task_id: task.to_string(),
            turn_id: turn.to_string(),
            decision,
            attempt,
            provider: "groq".into(),
            model: "fixture-model".into(),
            prompt_tokens: None,
            completion_tokens: output,
            total_tokens: None,
            cached_prompt_tokens: None,
            reasoning_completion_tokens: None,
        };
        let start = |turn: Uuid| StreamEvent::TurnStarted {
            task_id: task.to_string(),
            turn_id: turn.to_string(),
        };
        let steps = [
            (report(first, 1, 1, Some(5)), None),
            (start(first), None),
            (
                report(first, 1, 1, Some(5)),
                Some(" | Last token report: out 5"),
            ),
            (
                report(first, 1, 1, Some(9)),
                Some(" | Last token report: out 5"),
            ),
            (
                report(first, 2, 2, Some(9)),
                Some(" | Last token report: out 5"),
            ),
            (
                StreamEvent::TaskActivityRecorded {
                    task_id: task.to_string(),
                    turn_id: second.to_string(),
                    activity_position: 1,
                    kind: TaskActivityKind::FileRead,
                    tool_call_id: None,
                },
                None,
            ),
            (report(second, 1, 1, Some(9)), None),
            (report(first, 3, 1, Some(9)), None),
            (start(second), None),
            (
                report(second, 1, 1, Some(0)),
                Some(" | Last token report: out 0"),
            ),
            (report(second, 2, 1, None), None),
            (
                report(second, 3, 1, Some(7)),
                Some(" | Last token report: out 7"),
            ),
            (
                StreamEvent::TaskOutcome {
                    task_id: task.to_string(),
                    turn_id: first.to_string(),
                    outcome: TaskInvocationOutcome::Failed,
                },
                None,
            ),
        ];
        let mut capture = EventCapture::live();
        for (index, (event, expected)) in steps.into_iter().enumerate() {
            capture
                .apply(StreamEnvelope {
                    version: 1,
                    sequence: (index + 1) as u64,
                    event,
                })
                .unwrap();
            assert_eq!(
                capture.live_status(false).label_and_usage(80).1.as_deref(),
                expected
            );
            assert_eq!(capture.live_status(false).label_and_usage(16).1, None);
            assert_eq!(capture.live_status(true).label_and_usage(80).1, None);
        }
        assert_eq!(capture.live_status(false).label(80), "Outcome: failed");
    }

    #[test]
    fn live_file_read_metadata_never_substitutes_for_a_task_outcome() {
        let task = Uuid::new_v4();
        let activity = |kind| StreamEvent::TaskActivityRecorded {
            task_id: task.to_string(),
            turn_id: Uuid::new_v4().to_string(),
            activity_position: 1,
            kind,
            tool_call_id: Some("test-only-tool-identifier".into()),
        };
        for kind in [TaskActivityKind::FileRead, TaskActivityKind::FileRangeRead] {
            let view = EventCapture::decode(&encode([activity(kind)])).unwrap();
            assert_eq!(view.live_status(false).label(32), "Activity: file read");
            assert_eq!(view.live_status(false).label(12), "File read");
            assert_eq!(
                view.live_status(true).label(32),
                "Stream ended; outcome unknown"
            );
            assert_eq!(view.text(), "No reply text recorded.");
            assert_eq!(view.recorded_status().label(32), "No outcome recorded");
        }
        let view = EventCapture::decode(&encode([
            activity(TaskActivityKind::FileRead),
            activity(TaskActivityKind::Continued),
        ]))
        .unwrap();
        assert_eq!(view.live_status(false).label(32), "Activity: file read");
        let view = EventCapture::decode(&encode([activity(TaskActivityKind::Completed)])).unwrap();
        assert_eq!(view.live_status(false).label(32), "Activity received");
        let view = EventCapture::decode(&encode([
            activity(TaskActivityKind::FileRead),
            outcome(task),
        ]))
        .unwrap();
        assert_eq!(view.live_status(false).label(32), "Outcome: succeeded");
    }

    #[test]
    fn live_action_warnings_are_visible_without_becoming_invocation_outcomes() {
        let task = Uuid::new_v4();
        let turn = Uuid::new_v4();
        let activity = |activity_position, kind| StreamEvent::TaskActivityRecorded {
            task_id: task.to_string(),
            turn_id: turn.to_string(),
            activity_position,
            kind,
            tool_call_id: Some("hidden-tool-id".into()),
        };
        let bytes = encode([
            activity(1, TaskActivityKind::ActionFailed),
            activity(2, TaskActivityKind::Continued),
            activity(3, TaskActivityKind::BudgetExhausted),
            outcome(task),
        ]);
        let mut reader = JsonlEventReader::new(
            bytes.as_slice(),
            NonZeroUsize::new(MAX_CAPTURE_BYTES).unwrap(),
        );
        let mut live = EventCapture::live();
        live.apply(reader.next_event().unwrap().unwrap()).unwrap();
        assert_eq!(live.live_status(false).label(40), "Activity: action failed");
        assert_eq!(live.live_status(false).label(12), "Action error");
        assert_eq!(
            live.live_status(true).label(32),
            "Stream ended; outcome unknown"
        );
        live.apply(reader.next_event().unwrap().unwrap()).unwrap();
        assert_eq!(live.live_status(false).label(12), "Action error");
        live.apply(reader.next_event().unwrap().unwrap()).unwrap();
        assert_eq!(
            live.live_status(false).label(40),
            "Activity: action budget exhausted"
        );
        assert_eq!(live.live_status(false).label(12), "Budget limit");
        assert_eq!(live.text(), "[Action failed]\n[Action budget exhausted]\n");
        live.apply(reader.next_event().unwrap().unwrap()).unwrap();
        assert_eq!(live.live_status(false).label(32), "Outcome: succeeded");
        let recorded = EventCapture::decode(&bytes).unwrap();
        assert_eq!(recorded.text(), "No reply text recorded.");
        assert_eq!(
            recorded.recorded_status().label(32),
            "Recorded outcome: succeeded"
        );
    }

    #[test]
    fn live_turn_divider_only_follows_a_change_between_visible_activity_turns() {
        let task = Uuid::new_v4();
        let before = Uuid::new_v4().to_string();
        let after = Uuid::new_v4().to_string();
        let activity = |position, turn_id: &str, kind| StreamEvent::TaskActivityRecorded {
            task_id: task.to_string(),
            turn_id: turn_id.to_owned(),
            activity_position: position,
            kind,
            tool_call_id: None,
        };
        let bytes = encode([
            activity(1, &before, TaskActivityKind::FileCreated),
            activity(2, &before, TaskActivityKind::Continued),
            activity(3, &after, TaskActivityKind::Continued),
            activity(4, "invalid-turn", TaskActivityKind::FileRead),
            activity(5, &after, TaskActivityKind::FileRead),
            activity(6, &after, TaskActivityKind::FileCreated),
        ]);
        let mut reader = JsonlEventReader::new(
            bytes.as_slice(),
            NonZeroUsize::new(MAX_CAPTURE_BYTES).unwrap(),
        );
        let mut live = EventCapture::live();
        while let Some(event) = reader.next_event().unwrap() {
            live.apply(event).unwrap();
        }
        assert_eq!(
            live.text(),
            "[File created]\n[File read]\n[Turn changed]\n[File read]\n[File created]\n"
        );
        assert_eq!(
            live.live_status(true).label(32),
            "Stream ended; outcome unknown"
        );
        assert_eq!(
            EventCapture::decode(&bytes).unwrap().text(),
            "No reply text recorded."
        );
    }

    #[test]
    fn live_file_reads_stay_between_replies_without_leaking_metadata() {
        let task = Uuid::new_v4();
        let turn = Uuid::new_v4();
        let activity = |position, kind| StreamEvent::TaskActivityRecorded {
            task_id: task.to_string(),
            turn_id: turn.to_string(),
            activity_position: position,
            kind,
            tool_call_id: Some("hidden-tool-id".into()),
        };
        let events = [
            delta("Before"),
            activity(1, TaskActivityKind::FileRead),
            activity(2, TaskActivityKind::Continued),
            delta("After"),
            activity(3, TaskActivityKind::FileRangeRead),
            StreamEvent::TextDelta {
                item_id: "another-item".into(),
                text: "Later".into(),
            },
            outcome(task),
        ];
        let bytes = encode(events);
        let mut reader = JsonlEventReader::new(
            bytes.as_slice(),
            NonZeroUsize::new(MAX_CAPTURE_BYTES).unwrap(),
        );
        let mut live = EventCapture::live();
        while let Some(event) = reader.next_event().unwrap() {
            live.apply(event).unwrap();
        }
        assert_eq!(
            live.display_text(),
            Some("Before\n[File read]\nAfter\n[File read]\nLater")
        );
        assert_eq!(live.live_status(false).label(32), "Outcome: succeeded");
        assert_eq!(
            EventCapture::decode(&bytes).unwrap().text(),
            "BeforeAfter\nLater"
        );
    }

    #[test]
    fn live_file_changes_and_failed_actions_do_not_infer_an_outcome() {
        let mut live = EventCapture::live();
        let task = Uuid::new_v4();
        let turn = Uuid::new_v4();
        let activity = |sequence, kind| StreamEnvelope {
            version: 1,
            sequence,
            event: StreamEvent::TaskActivityRecorded {
                task_id: task.to_string(),
                turn_id: turn.to_string(),
                activity_position: sequence,
                kind,
                tool_call_id: Some("hidden-change-tool-id".into()),
            },
        };
        for (index, kind) in [
            TaskActivityKind::FileCreated,
            TaskActivityKind::Continued,
            TaskActivityKind::ActionFailed,
            TaskActivityKind::TextReplaced,
        ]
        .into_iter()
        .enumerate()
        {
            live.apply(activity(index as u64 + 1, kind)).unwrap();
        }
        assert_eq!(
            live.display_text(),
            Some("[File created]\n[Action failed]\n[Text replaced]\n")
        );
        assert_eq!(live.live_status(false).label(32), "Activity received");
        assert_eq!(
            live.live_status(true).label(32),
            "Stream ended; outcome unknown"
        );
    }

    #[test]
    fn live_action_budget_label_is_not_an_invocation_outcome() {
        let task_id = Uuid::new_v4().to_string();
        let turn_id = Uuid::new_v4().to_string();
        let activity = StreamEvent::TaskActivityRecorded {
            task_id: task_id.clone(),
            turn_id: turn_id.clone(),
            activity_position: 1,
            kind: TaskActivityKind::BudgetExhausted,
            tool_call_id: Some("hidden-budget-tool-id".into()),
        };
        let bytes = encode(vec![activity.clone()]);
        let mut live = EventCapture::live();
        live.apply(StreamEnvelope {
            version: 1,
            sequence: 1,
            event: activity,
        })
        .unwrap();
        assert_eq!(live.display_text(), Some("[Action budget exhausted]\n"));
        assert_eq!(
            live.live_status(true).label(32),
            "Stream ended; outcome unknown"
        );
        assert_eq!(EventCapture::decode(&bytes).unwrap().display_text(), None);

        live.apply(StreamEnvelope {
            version: 1,
            sequence: 2,
            event: StreamEvent::TaskOutcome {
                task_id,
                turn_id,
                outcome: TaskInvocationOutcome::Failed,
            },
        })
        .unwrap();
        assert_eq!(live.live_status(false).label(32), "Outcome: failed");
        assert_eq!(live.display_text(), Some("[Action budget exhausted]\n"));
    }

    #[test]
    fn live_directory_activity_is_redacted_and_does_not_imply_a_task_outcome() {
        let task = Uuid::new_v4();
        let turn = Uuid::new_v4();
        let activity = |kind| StreamEvent::TaskActivityRecorded {
            task_id: task.to_string(),
            turn_id: turn.to_string(),
            activity_position: 1,
            kind,
            tool_call_id: Some("hidden-directory-tool-id".into()),
        };
        let bytes = encode(vec![
            activity(TaskActivityKind::DirectoryCreated),
            activity(TaskActivityKind::Continued),
            activity(TaskActivityKind::DirectoryListed),
        ]);
        let mut reader = JsonlEventReader::new(
            bytes.as_slice(),
            NonZeroUsize::new(MAX_CAPTURE_BYTES).unwrap(),
        );
        let mut live = EventCapture::live();
        while let Some(event) = reader.next_event().unwrap() {
            live.apply(event).unwrap();
        }
        assert_eq!(
            live.display_text(),
            Some("[Directory created]\n[Directory listed]\n")
        );
        assert_eq!(live.live_status(false).label(32), "Activity received");
        assert_eq!(
            live.live_status(true).label(32),
            "Stream ended; outcome unknown"
        );
        assert_eq!(EventCapture::decode(&bytes).unwrap().display_text(), None);
    }

    #[test]
    fn live_text_search_draws_only_one_fixed_label_per_typed_event() {
        let mut live = EventCapture::live();
        let task = Uuid::new_v4();
        let turn = Uuid::new_v4();
        for (i, kind) in [
            TaskActivityKind::TextSearched,
            TaskActivityKind::Continued,
            TaskActivityKind::TreeTextSearched,
            TaskActivityKind::ActionFailed,
        ]
        .into_iter()
        .enumerate()
        {
            let sequence = i as u64 + 1;
            live.apply(StreamEnvelope {
                version: 1,
                sequence,
                event: StreamEvent::TaskActivityRecorded {
                    task_id: task.to_string(),
                    turn_id: turn.to_string(),
                    activity_position: sequence,
                    kind,
                    tool_call_id: Some("hidden-search-tool-id".into()),
                },
            })
            .unwrap();
        }
        assert_eq!(
            live.display_text(),
            Some("[Text search]\n[Text search]\n[Action failed]\n")
        );
        assert_eq!(live.live_status(false).label(32), "Activity: action failed");
        assert_eq!(
            live.live_status(true).label(32),
            "Stream ended; outcome unknown"
        );
    }

    #[test]
    fn live_cargo_completion_is_neutral_and_does_not_expose_tool_metadata() {
        let task = Uuid::new_v4();
        let bytes = encode([
            delta("Before"),
            StreamEvent::TaskActivityRecorded {
                task_id: task.to_string(),
                turn_id: Uuid::new_v4().to_string(),
                activity_position: 1,
                kind: TaskActivityKind::OfflineCargoTestFinished,
                tool_call_id: Some("synthetic-id-not-for-display".into()),
            },
            outcome(task),
        ]);
        let mut reader = JsonlEventReader::new(
            bytes.as_slice(),
            NonZeroUsize::new(MAX_CAPTURE_BYTES).unwrap(),
        );
        let mut live = EventCapture::live();
        for _ in 0..2 {
            live.apply(reader.next_event().unwrap().unwrap()).unwrap();
        }
        assert_eq!(live.text(), "Before\n[Cargo test finished]\n");
        assert_eq!(
            live.live_status(false).label(32),
            "Activity: Cargo test finished"
        );
        assert_eq!(live.live_status(false).label(12), "Test ended");
        assert_eq!(
            live.live_status(true).label(32),
            "Stream ended; outcome unknown"
        );
        live.apply(reader.next_event().unwrap().unwrap()).unwrap();
        assert_eq!(live.live_status(false).label(32), "Outcome: succeeded");
        let recorded = EventCapture::decode(&bytes).unwrap();
        assert_eq!(recorded.text(), "Before");
        assert_eq!(
            recorded.recorded_status().label(32),
            "Recorded outcome: succeeded"
        );
    }

    #[test]
    fn live_process_completion_reports_neither_status_code_nor_task_success() {
        let task = Uuid::new_v4().to_string();
        let turn = Uuid::new_v4().to_string();
        let emit_activity = |activity_position, kind| StreamEvent::TaskActivityRecorded {
            task_id: task.clone(),
            turn_id: turn.clone(),
            activity_position,
            kind,
            tool_call_id: Some("synthetic-process-id".into()),
        };
        let events = encode([
            emit_activity(1, TaskActivityKind::ProcessFinished),
            StreamEvent::ProcessOutputDelta {
                item_id: "synthetic-output".into(),
                task_id: task.clone(),
                turn_id: turn.clone(),
                run_id: Uuid::new_v4().to_string(),
                output_sequence: 1,
                stream: krypper::streaming::ProcessOutputStream::Stdout,
                bytes: b"hidden fixture output".to_vec(),
            },
            emit_activity(2, TaskActivityKind::Continued),
            emit_activity(3, TaskActivityKind::OfflineReadOnlyExecFinished),
        ]);
        let mut reader = JsonlEventReader::new(
            events.as_slice(),
            NonZeroUsize::new(MAX_CAPTURE_BYTES).unwrap(),
        );
        let mut live = EventCapture::live();
        while let Some(event) = reader.next_event().unwrap() {
            live.apply(event).unwrap();
        }
        assert_eq!(
            live.display_text(),
            Some("[Process finished]\n[Process finished]\n")
        );
        assert_eq!(live.live_status(false).label(32), "Activity received");
        assert_eq!(
            live.live_status(true).label(32),
            "Stream ended; outcome unknown"
        );
        assert_eq!(
            EventCapture::decode(&events).unwrap().text(),
            "No reply text recorded."
        );
    }

    #[test]
    fn live_file_read_labels_do_not_consume_reply_budget() {
        let events = encode([
            StreamEvent::TaskActivityRecorded {
                task_id: Uuid::new_v4().to_string(),
                turn_id: Uuid::new_v4().to_string(),
                activity_position: 1,
                kind: TaskActivityKind::FileRead,
                tool_call_id: None,
            },
            delta(&"a".repeat(MAX_TEXT_BYTES)),
            delta("b"),
        ]);
        let mut reader = JsonlEventReader::new(
            events.as_slice(),
            NonZeroUsize::new(MAX_CAPTURE_BYTES).unwrap(),
        );
        let mut live = EventCapture::live();
        live.apply(reader.next_event().unwrap().unwrap()).unwrap();
        live.apply(reader.next_event().unwrap().unwrap()).unwrap();
        assert_eq!(live.display_text().unwrap().len(), MAX_TEXT_BYTES + 12);
        live.apply(reader.next_event().unwrap().unwrap()).unwrap();
        assert!(live
            .display_text()
            .unwrap()
            .ends_with("\n[More text omitted]\n"));
    }

    #[test]
    fn live_only_omits_excess_text_and_preserves_authoritative_outcome() {
        let task = Uuid::new_v4();
        let portion = "a".repeat(MAX_TEXT_BYTES - 1);
        let events = encode([
            delta(&portion),
            delta("é"),
            delta("hidden"),
            StreamEvent::TaskActivityRecorded {
                task_id: task.to_string(),
                turn_id: Uuid::new_v4().to_string(),
                activity_position: 1,
                kind: TaskActivityKind::FileRead,
                tool_call_id: None,
            },
            outcome(task),
        ]);
        assert!(EventCapture::decode(&events).is_err());
        let mut reader = JsonlEventReader::new(
            events.as_slice(),
            NonZeroUsize::new(MAX_CAPTURE_BYTES).unwrap(),
        );
        let mut live = EventCapture::live();
        while let Some(event) = reader.next_event().unwrap() {
            live.apply(event).unwrap();
        }
        assert_eq!(
            live.display_text().unwrap(),
            format!("{portion}\n[More text omitted]\n[File read]\n")
        );
        assert_eq!(live.live_status(false).label(32), "Outcome: succeeded");
    }

    #[test]
    fn omitted_live_text_still_rejects_terminal_controls() {
        let events = encode([delta(&"a".repeat(MAX_TEXT_BYTES + 1)), delta("\x1b")]);
        let mut reader = JsonlEventReader::new(
            events.as_slice(),
            NonZeroUsize::new(MAX_CAPTURE_BYTES).unwrap(),
        );
        let mut live = EventCapture::live();
        live.apply(reader.next_event().unwrap().unwrap()).unwrap();
        assert!(live.apply(reader.next_event().unwrap().unwrap()).is_err());
        assert_eq!(live.display_text(), Some("[More text omitted]\n"));
    }

    #[test]
    fn recorded_text_and_outcome_are_read_only_with_no_implicit_success() {
        let text = delta("first\n\tsecond");
        let capture = EventCapture::decode(&encode([text.clone()])).unwrap();
        assert_eq!(capture.text(), "first\n second");
        assert_eq!(capture.recorded_status().label(80), "No outcome recorded");
        let capture = EventCapture::decode(&encode([text, outcome(Uuid::new_v4())])).unwrap();
        assert_eq!(
            capture.recorded_status().label(80),
            "Recorded outcome: succeeded"
        );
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
    fn recovers_only_complete_recorded_frames_without_inferred_outcome() {
        let mut bytes = encode([delta("validated reply")]);
        let prefix_len = bytes.len();
        // Even an otherwise valid outcome is not a frame without its delimiter.
        let mut suffix = encode([delta("validated reply"), outcome(Uuid::new_v4())]);
        suffix.pop();
        bytes.extend_from_slice(&suffix[prefix_len..]);

        assert!(EventCapture::decode(&bytes).is_err());
        let recovered = EventCapture::decode_recovering_tail(&bytes).unwrap();
        assert_eq!(recovered.text(), "validated reply");
        assert!(recovered.outcome.is_none());
        assert_eq!(
            recovered.recorded_status().label(80),
            "Incomplete capture: no outcome recorded"
        );
        let status = recovered.recorded_status();
        assert_eq!(status.label(12), "Incomplete");
        assert_eq!(status.label(10), "Incomplete");
        for width in 1..10 {
            assert_eq!(status.label(width), "!", "width {width}");
        }
        assert_eq!(status.label(0), "");
        assert!(
            !EventCapture::decode_recovering_tail(&bytes[..prefix_len])
                .unwrap()
                .recovered_incomplete_tail
        );
    }

    #[test]
    fn recovery_keeps_strict_validation_for_complete_records_and_capture_bounds() {
        assert!(EventCapture::decode_recovering_tail(b"{partial").is_err());
        assert!(EventCapture::decode_recovering_tail(&vec![b'x'; MAX_CAPTURE_BYTES + 1]).is_err());
        let prefix = encode([delta("validated reply")]);
        for invalid_tail in [b"{broken}\n{truncated".as_slice(), b"\n{truncated"] {
            let mut bytes = prefix.clone();
            bytes.extend_from_slice(invalid_tail);
            assert!(EventCapture::decode_recovering_tail(&bytes).is_err());
        }

        let identity = StreamEvent::ActivityPositionUpdated {
            task_id: Uuid::new_v4().to_string(),
            lifecycle_position: 1,
            activity_position: 0,
        };
        let mut mismatched = encode([identity, outcome(Uuid::new_v4())]);
        mismatched.extend_from_slice(b"{truncated");
        assert!(EventCapture::decode_recovering_tail(&mismatched).is_err());

        let mut terminal = encode([outcome(Uuid::new_v4())]);
        let complete = EventCapture::decode_recovering_tail(&terminal).unwrap();
        assert_eq!(
            complete.recorded_status().label(80),
            "Recorded outcome: succeeded"
        );
        terminal.extend_from_slice(b"{truncated");
        assert!(EventCapture::decode_recovering_tail(&terminal).is_err());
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
