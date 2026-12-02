use super::*;
use std::collections::{HashMap, HashSet};

pub(super) fn validate_task_checkpoint(task: &Task) -> Result<(), TaskSessionCheckpointError> {
    let turns_by_id: HashMap<Uuid, &Turn> = task.turns.iter().map(|turn| (turn.id, turn)).collect();
    if turns_by_id.len() != task.turns.len() {
        return Err(TaskSessionCheckpointError::InvalidCheckpoint);
    }

    let mut task_state = TaskState::Pending;
    let mut task_event_index = 0;
    let mut created_turn_index = 0;
    let mut seen_turns = HashSet::with_capacity(task.turns.len());
    let mut turn_states = HashMap::with_capacity(task.turns.len());
    let mut turn_event_indices = HashMap::with_capacity(task.turns.len());
    for (index, event) in task.history.iter().enumerate() {
        if event.task_id != task.id || event.sequence != checkpoint_sequence(index)? {
            return Err(TaskSessionCheckpointError::InvalidCheckpoint);
        }
        match event.transition {
            TaskHistoryTransition::Task {
                previous_state,
                new_state,
            } => {
                let task_event = task
                    .events
                    .get(task_event_index)
                    .ok_or(TaskSessionCheckpointError::InvalidCheckpoint)?;
                if task_event.task_id != task.id
                    || task_event.sequence != checkpoint_sequence(task_event_index)?
                    || task_event.previous_state != previous_state
                    || task_event.new_state != new_state
                    || task_state != previous_state
                    || !task_state.can_transition_to(new_state)
                    || (new_state.is_terminal()
                        && turn_states
                            .values()
                            .any(|state| matches!(state, TurnState::Pending | TurnState::Running)))
                {
                    return Err(TaskSessionCheckpointError::InvalidCheckpoint);
                }
                task_state = new_state;
                task_event_index += 1;
            }
            TaskHistoryTransition::TurnCreated {
                turn_id,
                initial_state,
            } => {
                let expected_turn = task
                    .turns
                    .get(created_turn_index)
                    .ok_or(TaskSessionCheckpointError::InvalidCheckpoint)?;
                if task_state.is_terminal()
                    || initial_state != TurnState::Pending
                    || expected_turn.id != turn_id
                    || !seen_turns.insert(turn_id)
                    || !turns_by_id.contains_key(&turn_id)
                {
                    return Err(TaskSessionCheckpointError::InvalidCheckpoint);
                }
                turn_states.insert(turn_id, initial_state);
                turn_event_indices.insert(turn_id, 0_usize);
                created_turn_index += 1;
            }
            TaskHistoryTransition::Turn {
                turn_id,
                previous_state,
                new_state,
            } => {
                let current_state = *turn_states
                    .get(&turn_id)
                    .ok_or(TaskSessionCheckpointError::InvalidCheckpoint)?;
                if current_state != previous_state
                    || !current_state.can_transition_to(new_state)
                    || (current_state == TurnState::Pending
                        && new_state == TurnState::Running
                        && task_state != TaskState::Running)
                {
                    return Err(TaskSessionCheckpointError::InvalidCheckpoint);
                }
                let turn = turns_by_id
                    .get(&turn_id)
                    .ok_or(TaskSessionCheckpointError::InvalidCheckpoint)?;
                let turn_event_index = *turn_event_indices
                    .get(&turn_id)
                    .ok_or(TaskSessionCheckpointError::InvalidCheckpoint)?;
                let turn_event = turn
                    .events
                    .get(turn_event_index)
                    .ok_or(TaskSessionCheckpointError::InvalidCheckpoint)?;
                if turn_event.task_id != task.id
                    || turn_event.turn_id != turn_id
                    || turn_event.sequence != checkpoint_sequence(turn_event_index)?
                    || turn_event.previous_state != previous_state
                    || turn_event.new_state != new_state
                {
                    return Err(TaskSessionCheckpointError::InvalidCheckpoint);
                }
                turn_states.insert(turn_id, new_state);
                turn_event_indices.insert(
                    turn_id,
                    turn_event_index
                        .checked_add(1)
                        .ok_or(TaskSessionCheckpointError::InvalidCheckpoint)?,
                );
            }
        }
    }

    if task_event_index != task.events.len()
        || created_turn_index != task.turns.len()
        || task_state != task.state
        || turn_states.len() != task.turns.len()
    {
        return Err(TaskSessionCheckpointError::InvalidCheckpoint);
    }

    let activity_by_turn = index_restored_activity_history(task, &turns_by_id)?;

    for turn in &task.turns {
        if turn.task_id != task.id
            || turn_states.get(&turn.id) != Some(&turn.state)
            || turn_event_indices.get(&turn.id) != Some(&turn.events.len())
        {
            return Err(TaskSessionCheckpointError::InvalidCheckpoint);
        }
        if turn.state == TurnState::Running {
            return Err(TaskSessionCheckpointError::RunningTurn {
                task_id: task.id,
                turn_id: turn.id,
            });
        }
        let outcome_is_consistent = matches!(
            (turn.state, turn.outcome.as_ref()),
            (
                TurnState::Succeeded,
                None | Some(TurnOutcome::Success { .. })
            ) | (TurnState::Failed, None | Some(TurnOutcome::Failure { .. }))
                | (TurnState::Pending | TurnState::Cancelled, None)
        );
        if !outcome_is_consistent {
            return Err(TaskSessionCheckpointError::InvalidCheckpoint);
        }
        let expected_activity = activity_by_turn
            .get(&turn.id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if turn.activity_history.as_slice() != expected_activity
            || (!turn.activity_history.is_empty() && turn.state == TurnState::Pending)
        {
            return Err(TaskSessionCheckpointError::InvalidCheckpoint);
        }
    }

    if task.state.is_terminal()
        && turn_states
            .values()
            .any(|state| matches!(state, TurnState::Pending | TurnState::Running))
    {
        return Err(TaskSessionCheckpointError::InvalidCheckpoint);
    }
    Ok(())
}

fn index_restored_activity_history(
    task: &Task,
    turns_by_id: &HashMap<Uuid, &Turn>,
) -> Result<HashMap<Uuid, Vec<TurnActivitySummary>>, TaskSessionCheckpointError> {
    let mut activity_by_turn: HashMap<Uuid, Vec<TurnActivitySummary>> = HashMap::new();
    for (index, event) in task.activity_history.iter().enumerate() {
        if event.task_id != task.id
            || event.sequence != checkpoint_sequence(index)?
            || !turns_by_id.contains_key(&event.turn_id)
        {
            return Err(TaskSessionCheckpointError::InvalidCheckpoint);
        }
        activity_by_turn
            .entry(event.turn_id)
            .or_default()
            .push(event.summary);
    }
    Ok(activity_by_turn)
}

fn checkpoint_sequence(index: usize) -> Result<u64, TaskSessionCheckpointError> {
    u64::try_from(index)
        .ok()
        .and_then(|sequence| sequence.checked_add(1))
        .ok_or(TaskSessionCheckpointError::InvalidCheckpoint)
}
