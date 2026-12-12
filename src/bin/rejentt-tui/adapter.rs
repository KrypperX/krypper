//! Adapter for a credential-free scripted task, not a second agent runtime.

use rejentt::frontend::{
    FrontendProtocol, FrontendTaskSnapshot, FRONTEND_PROTOCOL_VERSION, TASK_HISTORY_CAPABILITY,
    TASK_SNAPSHOT_CAPABILITY, TASK_TERMINAL_OUTCOME_CAPABILITY,
};
use rejentt::streaming::{
    EventSink, StreamEmitter, StreamEnvelope, StreamEvent, TaskHistoryCursor, TaskInvocationOutcome,
};
use rejentt::task_lifecycle::{TaskSession, TaskState, TurnOutcome, TurnState};
use std::cell::{Ref, RefCell};
use std::fmt::Display;
use std::io;
use std::rc::Rc;
use uuid::Uuid;

const CHUNKS: &[&str] = &[
    "This scripted sample ",
    "is streaming ",
    "through Rejentt's ",
    "typed event sink. ",
    "No model or tool was called.",
];
const HISTORY_PAGE: usize = 16;

#[derive(Clone)]
struct Transcript(Rc<RefCell<PresentedRun>>);

struct PresentedRun {
    task_id: String,
    turn_id: String,
    text: String,
    terminal: Option<TaskInvocationOutcome>,
}

impl Transcript {
    fn new(task_id: Uuid, turn_id: Uuid) -> Self {
        Self(Rc::new(RefCell::new(PresentedRun {
            task_id: task_id.to_string(),
            turn_id: turn_id.to_string(),
            text: String::new(),
            terminal: None,
        })))
    }
}

impl EventSink for Transcript {
    type Error = io::Error;

    fn send(&mut self, envelope: &StreamEnvelope) -> io::Result<()> {
        let mut presented = self.0.borrow_mut();
        match &envelope.event {
            StreamEvent::TextDelta { item_id, text } => {
                // The scripted producer uses its turn ID as the sole text item.
                if item_id != &presented.turn_id
                    || presented.terminal.is_some()
                    || text.chars().any(char::is_control)
                    || presented.text.len().saturating_add(text.len()) > 1024
                {
                    return Err(io::Error::other("invalid fixture text"));
                }
                presented.text.push_str(text);
            }
            StreamEvent::TaskOutcome {
                task_id,
                turn_id,
                outcome,
            } => {
                if task_id != &presented.task_id
                    || turn_id != &presented.turn_id
                    || *outcome == TaskInvocationOutcome::Paused
                    || presented.terminal.is_some()
                {
                    return Err(io::Error::other("invalid fixture terminal outcome"));
                }
                presented.terminal = Some(*outcome);
            }
            _ => {}
        }
        Ok(())
    }
}

pub(super) struct Run {
    session: TaskSession,
    task_id: Uuid,
    turn_id: Uuid,
    protocol: FrontendProtocol,
    cursor: Option<TaskHistoryCursor>,
    emitter: StreamEmitter<Transcript>,
    transcript: Transcript,
    next_chunk: usize,
}

impl Run {
    pub(super) fn start() -> io::Result<Self> {
        let protocol = FrontendProtocol::negotiate(
            FRONTEND_PROTOCOL_VERSION,
            &[
                TASK_HISTORY_CAPABILITY,
                TASK_SNAPSHOT_CAPABILITY,
                TASK_TERMINAL_OUTCOME_CAPABILITY,
            ],
            &[],
        )
        .map_err(contract_error)?;
        let mut session = TaskSession::new();
        let task = session.create_task("Offline TUI fixture");
        task.transition(TaskState::Running)
            .map_err(contract_error)?;
        let task_id = task.id();
        let turn_id = task.create_turn().map_err(contract_error)?;
        task.transition_turn(turn_id, TurnState::Running)
            .map_err(contract_error)?;
        let transcript = Transcript::new(task_id, turn_id);
        let mut run = Self {
            session,
            task_id,
            turn_id,
            protocol,
            cursor: None,
            emitter: StreamEmitter::new(transcript.clone()),
            transcript,
            next_chunk: 0,
        };
        run.deliver_history()?;
        Ok(run)
    }

    pub(super) fn snapshot(&self) -> io::Result<FrontendTaskSnapshot> {
        self.protocol
            .task_snapshot(&self.session, self.task_id)
            .map_err(contract_error)
    }

    pub(super) fn running(&self) -> io::Result<bool> {
        Ok(self.snapshot()?.state == TaskState::Running)
    }

    pub(super) fn step(&mut self) -> io::Result<()> {
        if !self.running()? {
            return Ok(());
        }
        if let Some(text) = CHUNKS.get(self.next_chunk) {
            self.emitter
                .emit(StreamEvent::TextDelta {
                    item_id: self.turn_id.to_string(),
                    text: (*text).into(),
                })
                .map_err(|_| io::Error::other("fixture text delivery failed"))?;
            self.next_chunk += 1;
        } else {
            self.session
                .complete_turn(
                    self.task_id,
                    self.turn_id,
                    TurnOutcome::Success {
                        result: "Offline fixture complete".into(),
                    },
                )
                .map_err(contract_error)?;
            self.session
                .get_task_mut(self.task_id)
                .ok_or_else(|| io::Error::other("fixture task missing"))?
                .transition(TaskState::Succeeded)
                .map_err(contract_error)?;
            self.deliver_terminal()?;
        }
        Ok(())
    }

    pub(super) fn cancel(&mut self) -> io::Result<()> {
        if self.running()? {
            self.session
                .get_task_mut(self.task_id)
                .ok_or_else(|| io::Error::other("fixture task missing"))?
                .cancel()
                .map_err(contract_error)?;
            self.deliver_terminal()?;
        }
        Ok(())
    }

    pub(super) fn text(&self) -> Ref<'_, str> {
        Ref::map(self.transcript.0.borrow(), |presented| {
            presented.text.as_str()
        })
    }

    fn deliver_terminal(&mut self) -> io::Result<()> {
        self.deliver_history()?;
        let event = self
            .protocol
            .project_terminal_outcome(&self.session, self.task_id, self.turn_id)
            .map_err(contract_error)?
            .ok_or_else(|| io::Error::other("fixture task is not terminal"))?;
        self.emitter
            .emit(event)
            .map_err(|_| io::Error::other("fixture terminal delivery failed"))?;
        Ok(())
    }

    fn deliver_history(&mut self) -> io::Result<()> {
        let progress = self
            .protocol
            .prepare_task_history(&self.session, self.task_id, self.cursor, HISTORY_PAGE)
            .map_err(contract_error)?
            .deliver(&mut self.emitter)
            .map_err(|_| io::Error::other("fixture history delivery failed"))?;
        self.cursor = Some(progress.acknowledged);
        if progress.has_more {
            return Err(io::Error::other("fixture history exceeded its page budget"));
        }
        Ok(())
    }
}

fn contract_error(err: impl Display) -> io::Error {
    io::Error::other(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_preserves_streamed_prefix_and_stops_later_deltas() {
        let mut run = Run::start().unwrap();
        run.step().unwrap();
        assert_eq!(&*run.text(), CHUNKS[0]);
        assert_eq!(run.transcript.0.borrow().terminal, None);
        run.cancel().unwrap();
        run.step().unwrap();
        let view = run.snapshot().unwrap();
        assert_eq!(view.state, TaskState::Cancelled);
        assert_eq!(
            run.transcript.0.borrow().terminal,
            Some(TaskInvocationOutcome::Cancelled)
        );
        assert_eq!(view.latest_turn.unwrap().state(), TurnState::Cancelled);
        assert_eq!(run.cursor, Some(view.history_baseline));
        assert_eq!(&*run.text(), CHUNKS[0]);
    }

    #[test]
    fn completing_the_script_drains_history_to_the_authoritative_snapshot() {
        let mut run = Run::start().unwrap();
        for _ in 0..=CHUNKS.len() {
            run.step().unwrap();
        }
        let view = run.snapshot().unwrap();
        assert_eq!(view.state, TaskState::Succeeded);
        assert_eq!(
            run.transcript.0.borrow().terminal,
            Some(TaskInvocationOutcome::Succeeded)
        );
        assert_eq!(view.latest_turn.unwrap().state(), TurnState::Succeeded);
        assert_eq!(run.cursor, Some(view.history_baseline));
        assert_eq!(&*run.text(), CHUNKS.concat());
    }

    #[test]
    fn one_run_rejects_unrelated_or_late_events_without_altering_the_transcript() {
        let task_id = Uuid::new_v4();
        let turn_id = Uuid::new_v4();
        let transcript = Transcript::new(task_id, turn_id);
        let mut stream = StreamEmitter::new(transcript.clone());
        let delta = |item: Uuid, text: &str| StreamEvent::TextDelta {
            item_id: item.to_string(),
            text: text.into(),
        };
        let outcome = |task: Uuid, turn: Uuid, outcome| StreamEvent::TaskOutcome {
            task_id: task.to_string(),
            turn_id: turn.to_string(),
            outcome,
        };
        stream.emit(delta(turn_id, "prefix")).unwrap();
        assert!(stream.emit(delta(Uuid::new_v4(), "unrelated")).is_err());
        assert!(stream
            .emit(outcome(
                Uuid::new_v4(),
                turn_id,
                TaskInvocationOutcome::Succeeded
            ))
            .is_err());
        assert!(stream
            .emit(outcome(
                task_id,
                Uuid::new_v4(),
                TaskInvocationOutcome::Succeeded
            ))
            .is_err());
        assert!(stream
            .emit(outcome(task_id, turn_id, TaskInvocationOutcome::Paused))
            .is_err());
        assert_eq!(transcript.0.borrow().terminal, None);
        stream
            .emit(outcome(task_id, turn_id, TaskInvocationOutcome::Cancelled))
            .unwrap();
        assert!(stream.emit(delta(turn_id, "late")).is_err());
        assert!(stream
            .emit(outcome(task_id, turn_id, TaskInvocationOutcome::Succeeded))
            .is_err());
        assert_eq!(transcript.0.borrow().text, "prefix");
        assert_eq!(
            transcript.0.borrow().terminal,
            Some(TaskInvocationOutcome::Cancelled)
        );
    }
}
