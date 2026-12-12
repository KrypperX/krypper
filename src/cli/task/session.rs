use super::super::checkpoint_files::read_regular_task_checkpoint;
use crate::harness::recovery::{prepare_resumed_session, ResumeError};
use crate::task_lifecycle::{TaskSession, TaskState, TurnState};
use std::borrow::Cow;
use std::io;
use std::path::Path;

pub(super) struct PreparedTaskSession {
    pub(super) session: TaskSession,
    pub(super) task_id: uuid::Uuid,
    pub(super) turn_id: uuid::Uuid,
    pub(super) goal: String,
    pub(super) history_start: Option<crate::streaming::TaskHistoryCursor>,
}

pub(super) enum TaskSessionSetupError {
    Usage(Cow<'static, str>),
    HistoryCursor(super::super::task_history::CursorErrorCode),
    Io(io::Error),
}

impl From<io::Error> for TaskSessionSetupError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub(super) fn prepare_task_session(
    goal: Option<String>,
    workspace: Option<&Path>,
    resume: Option<&Path>,
    task_history_after: Option<&str>,
) -> Result<PreparedTaskSession, TaskSessionSetupError> {
    if let Some(path) = resume {
        let checkpoint = match read_regular_task_checkpoint(path) {
            Ok(checkpoint) => checkpoint,
            Err(cause) => {
                return Err(TaskSessionSetupError::Usage(Cow::Owned(format!(
                    "cannot read checkpoint '{}': {cause}",
                    path.display()
                ))));
            }
        };
        let prepared = match prepare_resumed_session(&checkpoint, workspace) {
            Ok(prepared) => prepared,
            Err(ResumeError::Checkpoint(cause)) => {
                return Err(TaskSessionSetupError::Usage(Cow::Owned(format!(
                    "cannot restore checkpoint '{}': {cause}",
                    path.display()
                ))));
            }
            Err(cause @ (ResumeError::TaskCount(_) | ResumeError::TaskNotRunning(_))) => {
                return Err(TaskSessionSetupError::Usage(Cow::Owned(cause.to_string())));
            }
            Err(ResumeError::SessionSetup(cause)) => return Err(TaskSessionSetupError::Io(cause)),
        };
        let history_start = task_history_after
            .map(|value| {
                super::super::task_history::live_cursor_from_saved_prefix(
                    value,
                    &prepared.session,
                    prepared.task_id,
                    prepared.saved_history_cursor,
                )
            })
            .transpose()
            .map_err(TaskSessionSetupError::HistoryCursor)?;
        Ok(PreparedTaskSession {
            history_start,
            session: prepared.session,
            task_id: prepared.task_id,
            turn_id: prepared.turn_id,
            goal: prepared.goal,
        })
    } else {
        let Some(goal) = goal else {
            return Err(TaskSessionSetupError::Usage(Cow::Borrowed(
                "the following argument is required: --goal",
            )));
        };
        let session = match workspace {
            Some(path) => match TaskSession::new_in_workspace(path) {
                Ok(session) => session,
                Err(cause) => {
                    return Err(TaskSessionSetupError::Usage(Cow::Owned(format!(
                        "invalid workspace path '{}': {cause}",
                        path.display()
                    ))));
                }
            },
            None => TaskSession::new(),
        };
        prepare_new_task_session(session, goal)
    }
}

pub(super) fn prepare_new_task_session(
    mut session: TaskSession,
    goal: String,
) -> Result<PreparedTaskSession, TaskSessionSetupError> {
    let task_id = session.create_task(goal.clone()).id();
    let turn_id = {
        let task = session
            .get_task_mut(task_id)
            .ok_or_else(|| io::Error::other("task was not found in its session"))?;
        task.transition(TaskState::Running)
            .map_err(io::Error::other)?;
        let turn_id = task.create_turn().map_err(io::Error::other)?;
        task.transition_turn(turn_id, TurnState::Running)
            .map_err(io::Error::other)?;
        turn_id
    };
    Ok(PreparedTaskSession {
        history_start: None,
        session,
        task_id,
        turn_id,
        goal,
    })
}
