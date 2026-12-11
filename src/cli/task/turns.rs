use super::super::checkpoint_files::write_task_checkpoint;
use super::super::fallback_runtime::TaskDecisionSource;
use super::super::outcome::write_observation;
use super::super::task_args::parse_task_action;
use super::verified_task::{run_verified_turn, VerifiedTaskControl, VerifiedTaskReport};
use super::MAX_TASK_ACTION_LINE_BYTES;
use crate::agent_loop::{
    BoundedDecisionSource, GoalTurnStopReason, WorkspaceAction, WorkspaceObservation,
};
use crate::brain::{ModelDecisionSource, ModelTokenUsage};
use crate::contracts::goal_turn::{task_cancellation_requested, DecisionSelection};
use crate::harness::execution::{
    run_goal_turn_with_budget_and_permission_gate, workspace_action_name, ActionPermissionGate,
    GoalTurnResult,
};
use crate::harness::recovery::prepare_checkpoint_for_pause;
use crate::harness::verification::reconcile_task_state;
use crate::streaming::{
    prepare_live_task_history_page, project_task_outcome, EmitError, EventSink, JsonlSink,
    StreamEnvelope, StreamEvent, TaskHistoryCursor, MAX_HISTORY_PAGE_PER_LOG,
};
use crate::task_lifecycle::{TaskSession, TurnState};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Instant;

fn model_usage_diagnostic(
    decision: usize,
    elapsed_ms: u64,
    usage: Option<ModelTokenUsage>,
) -> serde_json::Value {
    let usage = usage.unwrap_or_default();
    let mut event = serde_json::json!({
        "type": "model_token_usage",
        "decision": decision,
        "elapsed_ms": elapsed_ms,
        "prompt_tokens": usage.prompt_tokens,
        "completion_tokens": usage.completion_tokens,
        "total_tokens": usage.total_tokens,
    });
    if let Some(count) = usage.cached_prompt_tokens {
        event["cached_prompt_tokens"] = count.into();
    }
    if let Some(count) = usage.reasoning_completion_tokens {
        event["reasoning_completion_tokens"] = count.into();
    }
    event
}

#[cfg(test)]
#[test]
fn model_usage_diagnostic_preserves_legacy_aggregates_and_omits_unknown_details() {
    let base = model_usage_diagnostic(1, 17, None);
    assert_eq!(
        base,
        serde_json::json!({
            "type": "model_token_usage", "decision": 1, "elapsed_ms": 17,
            "prompt_tokens": null, "completion_tokens": null, "total_tokens": null,
        })
    );
    let details = model_usage_diagnostic(
        1,
        17,
        Some(ModelTokenUsage {
            prompt_tokens: Some(4),
            completion_tokens: Some(3),
            total_tokens: Some(7),
            cached_prompt_tokens: Some(0),
            reasoning_completion_tokens: Some(2),
        }),
    );
    assert_eq!(details["cached_prompt_tokens"], 0);
    assert_eq!(details["reasoning_completion_tokens"], 2);
    assert_eq!(details["prompt_tokens"], 4);
    assert_eq!(details["completion_tokens"], 3);
    assert_eq!(details["total_tokens"], 7);
}

pub(super) struct TaskOutput<'a> {
    stdout: &'a mut dyn Write,
    stderr: &'a mut dyn Write,
    json: bool,
}

impl<'a> TaskOutput<'a> {
    pub(super) fn new(stdout: &'a mut dyn Write, stderr: &'a mut dyn Write, json: bool) -> Self {
        Self {
            stdout,
            stderr,
            json,
        }
    }

    pub(super) fn human(&mut self) -> &mut dyn Write {
        if self.json {
            self.stderr
        } else {
            self.stdout
        }
    }

    fn diagnostic(&mut self) -> &mut dyn Write {
        self.stderr
    }

    fn events(&mut self) -> &mut dyn Write {
        if self.json {
            self.stdout
        } else {
            self.stderr
        }
    }
}

pub(super) struct TaskTurnOptions<'a> {
    pub(super) task_id: uuid::Uuid,
    pub(super) goal: &'a str,
    pub(super) max_actions: usize,
    pub(super) verified: bool,
    pub(super) verify_files: &'a [PathBuf],
    pub(super) checkpoint_out: Option<&'a Path>,
    pub(super) activity_jsonl: bool,
    pub(super) stream_events_jsonl: bool,
    pub(super) stream_text_jsonl: bool,
    pub(super) task_start_event: bool,
    pub(super) task_outcome_events: bool,
    pub(super) task_history_events: bool,
    pub(super) history_start: Option<TaskHistoryCursor>,
    pub(super) model_usage_jsonl: bool,
    pub(super) usage_route: Option<(&'static str, &'a str)>,
}

pub(super) struct TaskTurnSources<'a> {
    pub(super) turn_id: uuid::Uuid,
    pub(super) model_source: &'a mut Option<ModelDecisionSource>,
    pub(super) task_decision_source: &'a mut Option<TaskDecisionSource>,
    pub(super) task_cancellation: Option<&'a AtomicBool>,
    pub(super) initial_selection: Option<crate::routing::RoutingSelection>,
}

pub(super) struct TaskTurnRun {
    pub(super) turn_id: uuid::Uuid,
    pub(super) turn_results: Vec<GoalTurnResult>,
    pub(super) verified_report: Option<VerifiedTaskReport>,
    pub(super) paused_checkpoint: Option<PathBuf>,
    pub(super) actions_taken: usize,
    pub(super) usage_delivery_error: Option<io::Error>,
}

pub(super) fn run_task_turns(
    session: &mut TaskSession,
    mut reader: BufReader<&mut dyn Read>,
    writers: &mut TaskOutput<'_>,
    permission_gate: &mut ActionPermissionGate<'_>,
    options: TaskTurnOptions<'_>,
    sources: TaskTurnSources<'_>,
) -> io::Result<TaskTurnRun> {
    let TaskTurnOptions {
        task_id,
        goal,
        max_actions,
        verified,
        verify_files,
        checkpoint_out,
        activity_jsonl,
        stream_events_jsonl,
        stream_text_jsonl,
        task_start_event,
        task_outcome_events,
        task_history_events,
        history_start,
        model_usage_jsonl,
        usage_route,
    } = options;
    let TaskTurnSources {
        mut turn_id,
        model_source,
        task_decision_source,
        task_cancellation,
        initial_selection: mut last_reported_selection,
    } = sources;
    let mut line = Vec::new();
    let mut observation_number = 0;
    let mut decisions = 0;
    let mut output_error = None;
    let mut usage_delivery_error = None;
    let mut usage_stream_damaged = false;
    let mut usage_turn_announced = true;
    let mut actions_taken = 0;
    let mut turn_results = Vec::new();
    let mut verified_report = None;
    let mut correction_used = false;
    let mut paused_checkpoint = None;
    // The emitter's sequence is scoped to this CLI invocation, not TaskSession history.
    let mut stream_event_sequence = 1_u64;
    let mut last_stream_positions = Vec::new();
    let mut live_history_cursor = history_start;
    if task_start_event {
        let task = session
            .get_task(task_id)
            .ok_or_else(|| io::Error::other("task was not found in its session"))?;
        let turn = task
            .get_turn(turn_id)
            .ok_or_else(|| io::Error::other("turn was not found in its task"))?;
        if task.state() == crate::task_lifecycle::TaskState::Running
            && turn.state() == crate::task_lifecycle::TurnState::Running
        {
            write_stream_event(
                writers,
                &mut stream_event_sequence,
                StreamEvent::TurnStarted {
                    task_id: task_id.to_string(),
                    turn_id: turn_id.to_string(),
                },
            )?;
        }
    }
    loop {
        let mut displayed_observations = 0;
        let mut preceding_turns = Vec::new();
        let (result, stop_reason, reconcile_after_run, iteration_actions) = if verified {
            let Some(source) = model_source
                .as_mut()
                .and_then(ModelDecisionSource::ollama_source_mut)
            else {
                return Err(io::Error::other(
                    "verified mode requires a local Ollama model",
                ));
            };
            let mut control = VerifiedTaskControl {
                reader: &mut reader,
                line: &mut line,
                error: writers.diagnostic(),
            };
            let mut batch = run_verified_turn(
                session,
                task_id,
                turn_id,
                goal,
                max_actions - actions_taken,
                verify_files,
                !correction_used,
                checkpoint_out.is_some(),
                source,
                &mut control,
                permission_gate,
            )?;
            correction_used |= batch.correction_attempted;
            let stop_reason = batch.stop_reason;
            let report = VerifiedTaskReport {
                verification: batch.verification,
                correction_status: batch.correction_status,
                stop_reason,
                test_verification: batch.test_verification,
            };
            let iteration_actions = batch.actions_taken;
            let result = batch
                .turns
                .pop()
                .ok_or_else(|| io::Error::other("verified task did not produce a turn result"))?;
            preceding_turns = batch.turns;
            turn_id = result.turn_id();
            verified_report = Some(report);
            (result, stop_reason, false, iteration_actions)
        } else {
            let result = {
                let mut decision_source = CliDecisionSource {
                    source: task_decision_source,
                    decide: |task_decision_source: &mut Option<TaskDecisionSource>,
                             decision_goal: &str,
                             observations: &[WorkspaceObservation],
                             project_guidance: Option<&str>,
                             cancellation: Option<&AtomicBool>| {
                        let cancellation = cancellation.or(task_cancellation);
                        while displayed_observations < observations.len() {
                            if let Err(cause) = write_observation(
                                writers.human(),
                                observation_number + 1,
                                &observations[displayed_observations],
                            ) {
                                record_output_error(&mut output_error, cause);
                                return selection_without_id(WorkspaceAction::Unsupported {
                                    action: "unable to display action observation".to_owned(),
                                });
                            }
                            displayed_observations += 1;
                            observation_number += 1;
                        }
                        if let Err(cause) = writers.human().flush() {
                            record_output_error(&mut output_error, cause);
                            return selection_without_id(WorkspaceAction::Unsupported {
                                action: "unable to display action observation".to_owned(),
                            });
                        }

                        if task_cancellation_requested(cancellation) {
                            return selection_without_id(WorkspaceAction::Cancel);
                        }

                        decisions += 1;
                        if let Some(decision_source) = task_decision_source.as_mut() {
                            if let Err(cause) = writeln!(
                                writers.diagnostic(),
                                "model decision {decisions}/{max_actions}"
                            )
                            .and_then(|()| writers.diagnostic().flush())
                            {
                                record_output_error(&mut output_error, cause);
                                return selection_without_id(WorkspaceAction::Unsupported {
                                    action: "unable to display model decision progress".to_owned(),
                                });
                            }
                            let model_started = Instant::now();
                            let selection = if stream_text_jsonl {
                                let item_id = format!("decision-{decisions}");
                                let mut emit_text = |text| {
                                    if output_error.is_none() && !usage_stream_damaged {
                                        let event = StreamEvent::TextDelta {
                                            item_id: item_id.clone(),
                                            text,
                                        };
                                        if let Err(cause) = write_stream_event(
                                            writers,
                                            &mut stream_event_sequence,
                                            event,
                                        ) {
                                            record_output_error(&mut output_error, cause);
                                        }
                                    }
                                };
                                decision_source.choose_action_with_text_deltas(
                                    decision_goal,
                                    observations,
                                    project_guidance,
                                    cancellation,
                                    &mut emit_text,
                                )
                            } else {
                                decision_source.choose_action_with_metadata(
                                    decision_goal,
                                    observations,
                                    project_guidance,
                                    cancellation,
                                )
                            };
                            // Measure the decision, not delivery to a slow consumer.
                            let usage_elapsed_ms = model_usage_jsonl
                                .then(|| model_started.elapsed().as_millis() as u64);
                            let cancelled = task_cancellation_requested(cancellation);
                            let final_usage_route = usage_route.filter(|_| {
                                matches!(decision_source, TaskDecisionSource::Single { .. })
                            });
                            let usage = if (!cancelled && model_usage_jsonl)
                                || final_usage_route.is_some()
                            {
                                decision_source.take_token_usage()
                            } else {
                                None
                            };
                            if let (Some((provider, model)), Some(usage)) = (
                                final_usage_route.filter(|_| {
                                    output_error.is_none()
                                        && !usage_stream_damaged
                                        && usage_turn_announced
                                }),
                                usage,
                            ) {
                                let event = StreamEvent::TaskModelUsageFinal {
                                    task_id: task_id.to_string(),
                                    turn_id: turn_id.to_string(),
                                    decision: decisions as u64,
                                    attempt: 1,
                                    provider: provider.to_owned(),
                                    model: model.to_owned(),
                                    prompt_tokens: usage.prompt_tokens,
                                    completion_tokens: usage.completion_tokens,
                                    total_tokens: usage.total_tokens,
                                    cached_prompt_tokens: usage.cached_prompt_tokens,
                                    reasoning_completion_tokens: usage.reasoning_completion_tokens,
                                };
                                if let Err((cause, started)) = write_usage_stream_event(
                                    writers,
                                    &mut stream_event_sequence,
                                    event,
                                ) {
                                    // A wholly unsent advisory event must not prevent normal
                                    // events or the next turn. A started frame may be partial.
                                    usage_stream_damaged |= started;
                                    if usage_delivery_error.is_none() {
                                        usage_delivery_error = Some(cause);
                                    }
                                }
                            }
                            if cancelled || task_cancellation_requested(cancellation) {
                                return selection_without_id(WorkspaceAction::Cancel);
                            }
                            let action = selection.action.clone();
                            if let Some(report) = decision_source.take_observation_compaction() {
                                let event = serde_json::json!({
                                    "type": "observation_context_compacted",
                                    "decision": decisions,
                                    "original_bytes": report.original_bytes,
                                    "sent_bytes": report.sent_bytes,
                                    "compacted_fields": report.compacted_fields,
                                    "omitted_bytes": report.omitted_bytes,
                                });
                                if let Err(cause) = writeln!(
                                    writers.diagnostic(),
                                    "KRYPPER_CONTEXT_COMPACTION {event}"
                                )
                                .and_then(|()| writers.diagnostic().flush())
                                {
                                    record_output_error(&mut output_error, cause);
                                    return selection_without_id(WorkspaceAction::Unsupported {
                                        action: "unable to display context compaction report"
                                            .to_owned(),
                                    });
                                }
                            }
                            if let Some(selection) = decision_source.current_selection() {
                                if last_reported_selection.as_ref() != Some(&selection) {
                                    let _ = writeln!(
                                        writers.diagnostic(),
                                        "krypper: selected route {}/{} ({})",
                                        selection.provider.as_deref().unwrap_or("unknown"),
                                        selection.model,
                                        selection.reason.as_str()
                                    );
                                    last_reported_selection = Some(selection);
                                }
                            }
                            if let Some(elapsed_ms) = usage_elapsed_ms {
                                let event = model_usage_diagnostic(decisions, elapsed_ms, usage);
                                if let Err(cause) =
                                    writeln!(writers.diagnostic(), "KRYPPER_MODEL_USAGE {event}")
                                        .and_then(|()| writers.diagnostic().flush())
                                {
                                    record_output_error(&mut output_error, cause);
                                    return selection_without_id(WorkspaceAction::Unsupported {
                                        action: "unable to display model usage event".to_owned(),
                                    });
                                }
                            }
                            if let Err(cause) = writeln!(
                                writers.human(),
                                "Model selected action: {}",
                                workspace_action_name(&action)
                            ) {
                                record_output_error(&mut output_error, cause);
                                return selection_without_id(WorkspaceAction::Unsupported {
                                    action: "unable to display model action".to_owned(),
                                });
                            }
                            return selection;
                        }
                        if let Err(cause) = if activity_jsonl {
                            writeln!(writers.diagnostic(), "action {decisions}/{max_actions}> ")
                        } else {
                            write!(writers.diagnostic(), "action {decisions}/{max_actions}> ")
                        }
                        .and_then(|()| writers.diagnostic().flush())
                        {
                            record_output_error(&mut output_error, cause);
                            return selection_without_id(WorkspaceAction::Unsupported {
                                action: "unable to display action prompt".to_owned(),
                            });
                        }

                        line.clear();
                        let action = match (&mut reader)
                            .take(MAX_TASK_ACTION_LINE_BYTES as u64 + 1)
                            .read_until(b'\n', &mut line)
                        {
                            Ok(0) => WorkspaceAction::Unsupported {
                                action: "end of input before the next action".to_owned(),
                            },
                            Ok(bytes_read) if bytes_read > MAX_TASK_ACTION_LINE_BYTES => {
                                WorkspaceAction::Unsupported {
                                    action: format!(
                                "action line exceeds limit of {MAX_TASK_ACTION_LINE_BYTES} bytes"
                            ),
                                }
                            }
                            Ok(_) => match std::str::from_utf8(&line) {
                                Ok(line) => parse_task_action(line),
                                Err(cause) => WorkspaceAction::Unsupported {
                                    action: format!("input error: {cause}"),
                                },
                            },
                            Err(cause) => WorkspaceAction::Unsupported {
                                action: format!("input error: {cause}"),
                            },
                        };
                        selection_without_id(action)
                    },
                };
                run_goal_turn_with_budget_and_permission_gate(
                    session,
                    task_id,
                    turn_id,
                    goal,
                    max_actions - actions_taken,
                    &mut decision_source,
                    permission_gate,
                )
                .map_err(io::Error::other)?
            };
            let stop_reason = result.stop_reason();
            let iteration_actions = result.actions_taken();
            (result, stop_reason, true, iteration_actions)
        };
        actions_taken += iteration_actions;

        if reconcile_after_run {
            if stop_reason != GoalTurnStopReason::Cancelled {
                if let Some(decision_source) = task_decision_source.as_mut() {
                    decision_source
                        .reconcile_completed_turn(result.observations())
                        .map_err(io::Error::other)?;
                }
            }
            reconcile_task_state(session, task_id, stop_reason)?;
        }
        // Save an accepted pause before writing reports or events. Disconnecting
        // an output consumer must not discard the checkpoint.
        let pause_progress =
            if checkpoint_out.is_some() && stop_reason == GoalTurnStopReason::Continued {
                Some(advance_task_turn(
                    session,
                    task_id,
                    stop_reason,
                    checkpoint_out,
                ))
            } else {
                None
            };
        if verified {
            let observations = preceding_turns
                .iter()
                .chain(std::iter::once(&result))
                .flat_map(|turn| turn.observations());
            for observation in observations {
                if let Err(cause) =
                    write_observation(writers.human(), observation_number + 1, observation)
                {
                    if pause_progress.is_none() {
                        return Err(cause);
                    }
                    record_output_error(&mut output_error, cause);
                    break;
                }
                observation_number += 1;
            }
        }
        if activity_jsonl {
            if let Err(cause) =
                crate::streaming::write_activity_positions(session, writers.diagnostic())
            {
                record_output_error(&mut output_error, cause);
            }
        }
        if stream_events_jsonl && !usage_stream_damaged {
            // Reuse the authoritative metadata-only positions. Do not project
            // raw model deltas, tool arguments, or workspace observations.
            let positions = crate::streaming::snapshot_positions(session);
            for position in &positions {
                if last_stream_positions
                    .iter()
                    .any(|old: &crate::streaming::ActivityPosition| old == position)
                {
                    continue;
                }
                let event = StreamEvent::ActivityPositionUpdated {
                    task_id: position.task_id.clone(),
                    lifecycle_position: position.lifecycle_position,
                    activity_position: position.activity_position,
                };
                if let Err(cause) = write_stream_event(writers, &mut stream_event_sequence, event) {
                    record_output_error(&mut output_error, cause);
                    break;
                }
            }
            last_stream_positions = positions;
        }

        if task_history_events && output_error.is_none() && !usage_stream_damaged {
            if let Err(cause) = write_live_history(
                session,
                task_id,
                &mut live_history_cursor,
                writers,
                &mut stream_event_sequence,
            ) {
                record_output_error(&mut output_error, cause);
            }
        }

        let pause_progress = match pause_progress {
            Some(Ok(progress)) => Some(progress),
            Some(Err(checkpoint_error)) => {
                return match output_error.take() {
                    Some(output_error) => Err(io::Error::other(format!(
                        "pause checkpoint write failed: {checkpoint_error}; output delivery also failed: {output_error}"
                    ))),
                    None => Err(checkpoint_error),
                };
            }
            None => None,
        };
        if let Some(cause) = output_error.take() {
            return Err(cause);
        }
        if !verified {
            for observation in result.observations().iter().skip(displayed_observations) {
                write_observation(writers.human(), observation_number + 1, observation)?;
                observation_number += 1;
            }
        }
        turn_results.extend(preceding_turns);
        turn_results.push(result);

        let progress = match pause_progress {
            Some(progress) => progress,
            None => advance_task_turn(session, task_id, stop_reason, checkpoint_out)?,
        };
        match progress {
            TaskTurnProgress::Next(next_turn_id) => {
                turn_id = next_turn_id;
                // Only the combined opt-in needs each continued turn's
                // start. Preserve the original startup-only event otherwise.
                if task_start_event && usage_route.is_some() && !usage_stream_damaged {
                    let start = StreamEvent::TurnStarted {
                        task_id: task_id.to_string(),
                        turn_id: turn_id.to_string(),
                    };
                    usage_turn_announced = true;
                    if let Err((cause, started)) =
                        write_usage_stream_event(writers, &mut stream_event_sequence, start)
                    {
                        // A missing boundary cannot advertise usage for the
                        // new turn. Neither failure changes execution.
                        usage_turn_announced = false;
                        usage_stream_damaged |= started;
                        usage_delivery_error.get_or_insert(cause);
                    }
                }
            }
            TaskTurnProgress::Paused(path) => {
                paused_checkpoint = Some(path);
                break;
            }
            TaskTurnProgress::Stopped => break,
        }
    }

    if task_outcome_events && !usage_stream_damaged {
        if let Some(event) =
            project_task_outcome(session, task_id, turn_id, paused_checkpoint.is_some())?
        {
            write_stream_event(writers, &mut stream_event_sequence, event)?;
        }
    }
    Ok(TaskTurnRun {
        turn_id,
        turn_results,
        verified_report,
        paused_checkpoint,
        actions_taken,
        usage_delivery_error,
    })
}

fn write_live_history(
    session: &TaskSession,
    task_id: uuid::Uuid,
    cursor: &mut Option<TaskHistoryCursor>,
    writers: &mut TaskOutput<'_>,
    sequence: &mut u64,
) -> io::Result<()> {
    loop {
        let page =
            prepare_live_task_history_page(session, task_id, *cursor, MAX_HISTORY_PAGE_PER_LOG)
                .map_err(io::Error::other)?;
        let progress = page
            .deliver_with(|event| {
                write_stream_event(writers, sequence, event).map_err(EmitError::Sink)
            })
            .map_err(|failure| {
                *cursor = Some(failure.acknowledged);
                match failure.cause {
                    EmitError::Sink(error) => error,
                    EmitError::SequenceExhausted => {
                        io::Error::other("stream event sequence exhausted")
                    }
                }
            })?;
        *cursor = Some(progress.acknowledged);
        if !progress.has_more {
            return Ok(());
        }
    }
}

fn write_stream_event(
    writers: &mut TaskOutput<'_>,
    sequence: &mut u64,
    event: StreamEvent,
) -> io::Result<()> {
    write_event_to(writers.events(), sequence, event)
}

fn write_event_to(out: &mut dyn Write, sequence: &mut u64, event: StreamEvent) -> io::Result<()> {
    let next = sequence
        .checked_add(1)
        .ok_or_else(|| io::Error::other("stream event sequence exhausted"))?;
    JsonlSink::new(out).send(&StreamEnvelope {
        version: crate::streaming::STREAM_ENVELOPE_VERSION,
        sequence: *sequence,
        event,
    })?;
    *sequence = next;
    Ok(())
}

struct UsageEventWriter<'a> {
    inner: &'a mut dyn Write,
    started: bool,
}

impl Write for UsageEventWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.started |= written != 0;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn write_usage_stream_event(
    writers: &mut TaskOutput<'_>,
    sequence: &mut u64,
    event: StreamEvent,
) -> Result<(), (io::Error, bool)> {
    let mut out = UsageEventWriter {
        inner: writers.events(),
        started: false,
    };
    write_event_to(&mut out, sequence, event).map_err(|cause| (cause, out.started))
}

fn record_output_error(output_error: &mut Option<io::Error>, cause: io::Error) {
    *output_error = Some(match output_error.take() {
        Some(previous) => {
            io::Error::other(format!("{previous}; additional output failure: {cause}"))
        }
        None => cause,
    });
}

enum TaskTurnProgress {
    Next(uuid::Uuid),
    Paused(PathBuf),
    Stopped,
}

fn advance_task_turn(
    session: &mut TaskSession,
    task_id: uuid::Uuid,
    stop_reason: GoalTurnStopReason,
    checkpoint_out: Option<&Path>,
) -> io::Result<TaskTurnProgress> {
    if stop_reason != GoalTurnStopReason::Continued {
        return Ok(TaskTurnProgress::Stopped);
    }
    if let Some(path) = checkpoint_out {
        let checkpoint = prepare_checkpoint_for_pause(session, task_id)?;
        write_task_checkpoint(path, &checkpoint)?;
        return Ok(TaskTurnProgress::Paused(path.to_path_buf()));
    }
    let task = session
        .get_task_mut(task_id)
        .ok_or_else(|| io::Error::other("task was not found in its session"))?;
    let turn_id = task.create_turn().map_err(io::Error::other)?;
    task.transition_turn(turn_id, TurnState::Running)
        .map_err(io::Error::other)?;
    Ok(TaskTurnProgress::Next(turn_id))
}

struct CliDecisionSource<'a, F> {
    source: &'a mut Option<TaskDecisionSource>,
    decide: F,
}

impl<F> BoundedDecisionSource for CliDecisionSource<'_, F>
where
    F: FnMut(
        &mut Option<TaskDecisionSource>,
        &str,
        &[WorkspaceObservation],
        Option<&str>,
        Option<&AtomicBool>,
    ) -> DecisionSelection,
{
    fn choose_action(
        &mut self,
        goal: &str,
        observations: &[WorkspaceObservation],
    ) -> WorkspaceAction {
        (self.decide)(self.source, goal, observations, None, None).action
    }

    fn discard_unexecuted_action(&mut self, action: &WorkspaceAction) -> bool {
        self.source
            .as_mut()
            .is_none_or(|source| source.discard_unexecuted_action(action))
    }

    fn needs_root_project_guidance(&self) -> bool {
        self.source.is_some()
    }

    fn choose_action_with_root_project_guidance(
        &mut self,
        goal: &str,
        observations: &[WorkspaceObservation],
        guidance: Option<&str>,
    ) -> WorkspaceAction {
        (self.decide)(self.source, goal, observations, guidance, None).action
    }

    fn choose_action_with_cancellation(
        &mut self,
        goal: &str,
        observations: &[WorkspaceObservation],
        guidance: Option<&str>,
        cancellation: Option<&AtomicBool>,
    ) -> WorkspaceAction {
        self.choose_action_with_metadata(goal, observations, guidance, cancellation)
            .action
    }

    fn choose_action_with_metadata(
        &mut self,
        goal: &str,
        observations: &[WorkspaceObservation],
        guidance: Option<&str>,
        cancellation: Option<&AtomicBool>,
    ) -> DecisionSelection {
        let selection = (self.decide)(self.source, goal, observations, guidance, cancellation);
        if task_cancellation_requested(cancellation) {
            selection_without_id(WorkspaceAction::Cancel)
        } else {
            selection
        }
    }
}

fn selection_without_id(action: WorkspaceAction) -> DecisionSelection {
    DecisionSelection {
        action,
        tool_call_id: None,
    }
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;
    use crate::brain::{AdapterId, ModelDecisionSource, ProviderDecisionSource};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    struct MetadataProbe;

    impl BoundedDecisionSource for MetadataProbe {
        fn choose_action(
            &mut self,
            _goal: &str,
            _observations: &[WorkspaceObservation],
        ) -> WorkspaceAction {
            WorkspaceAction::Continue
        }

        fn choose_action_with_metadata(
            &mut self,
            _goal: &str,
            _observations: &[WorkspaceObservation],
            _guidance: Option<&str>,
            _cancellation: Option<&AtomicBool>,
        ) -> crate::contracts::goal_turn::DecisionSelection {
            crate::contracts::goal_turn::DecisionSelection {
                action: WorkspaceAction::Continue,
                tool_call_id: Some(
                    crate::contracts::tool_call_id::ToolCallId::parse("cli-source-call")
                        .expect("valid fixture call ID"),
                ),
            }
        }
    }

    impl ProviderDecisionSource for MetadataProbe {}

    struct CancellationProbe {
        cancellation: Arc<AtomicBool>,
        forwarded: Arc<AtomicBool>,
    }

    impl BoundedDecisionSource for CancellationProbe {
        fn choose_action(
            &mut self,
            _goal: &str,
            _observations: &[WorkspaceObservation],
        ) -> WorkspaceAction {
            WorkspaceAction::Continue
        }

        fn needs_root_project_guidance(&self) -> bool {
            true
        }

        fn choose_action_with_root_project_guidance(
            &mut self,
            _goal: &str,
            _observations: &[WorkspaceObservation],
            _guidance: Option<&str>,
        ) -> WorkspaceAction {
            self.cancellation.store(true, Ordering::SeqCst);
            WorkspaceAction::Continue
        }

        fn choose_action_with_cancellation(
            &mut self,
            _goal: &str,
            _observations: &[WorkspaceObservation],
            _guidance: Option<&str>,
            cancellation: Option<&AtomicBool>,
        ) -> WorkspaceAction {
            self.forwarded
                .store(cancellation.is_some(), Ordering::SeqCst);
            if let Some(cancellation) = cancellation {
                cancellation.store(true, Ordering::SeqCst);
            }
            WorkspaceAction::Continue
        }
    }

    impl ProviderDecisionSource for CancellationProbe {}

    #[test]
    fn cli_decision_wrapper_forwards_cancellation_to_the_selected_provider() {
        let cancellation = Arc::new(AtomicBool::new(false));
        let forwarded = Arc::new(AtomicBool::new(false));
        let model_source = ModelDecisionSource::from_source_for_test(
            AdapterId::new("cli-cancellation-test"),
            CancellationProbe {
                cancellation: Arc::clone(&cancellation),
                forwarded: Arc::clone(&forwarded),
            },
        );
        let mut task_source = Some(TaskDecisionSource::Single {
            source: model_source,
            selection: None,
        });
        let callback_cancellation = Arc::clone(&cancellation);
        let mut source = CliDecisionSource {
            source: &mut task_source,
            decide: move |source: &mut Option<TaskDecisionSource>,
                          goal: &str,
                          observations: &[WorkspaceObservation],
                          guidance: Option<&str>,
                          cancellation: Option<&AtomicBool>| {
                let selection = source
                    .as_mut()
                    .expect("model decision source")
                    .choose_action_with_metadata(goal, observations, guidance, cancellation);
                if task_cancellation_requested(cancellation)
                    || callback_cancellation.load(Ordering::SeqCst)
                {
                    selection_without_id(WorkspaceAction::Cancel)
                } else {
                    selection
                }
            },
        };

        let action = source.choose_action_with_cancellation("goal", &[], None, Some(&cancellation));

        assert_eq!(action, WorkspaceAction::Cancel);
        assert!(forwarded.load(Ordering::SeqCst));
    }

    #[test]
    fn cli_decision_wrapper_forwards_the_selected_call_id() {
        let model_source = ModelDecisionSource::from_source_for_test(
            AdapterId::new("cli-call-id-test"),
            MetadataProbe,
        );
        let mut task_source = Some(TaskDecisionSource::Single {
            source: model_source,
            selection: None,
        });
        let mut source = CliDecisionSource {
            source: &mut task_source,
            decide: |source: &mut Option<TaskDecisionSource>,
                     goal: &str,
                     observations: &[WorkspaceObservation],
                     guidance: Option<&str>,
                     cancellation: Option<&AtomicBool>| {
                source
                    .as_mut()
                    .expect("task decision source")
                    .choose_action_with_metadata(goal, observations, guidance, cancellation)
            },
        };

        let selection = source.choose_action_with_metadata("goal", &[], None, None);

        assert_eq!(selection.action, WorkspaceAction::Continue);
        assert_eq!(
            selection
                .tool_call_id
                .as_ref()
                .map(crate::contracts::tool_call_id::ToolCallId::as_str),
            Some("cli-source-call")
        );
    }

    #[test]
    fn task_decision_source_forwards_the_selected_call_id() {
        let model_source = ModelDecisionSource::from_source_for_test(
            AdapterId::new("task-call-id-test"),
            MetadataProbe,
        );
        let mut source = TaskDecisionSource::Single {
            source: model_source,
            selection: None,
        };

        let selection = source.choose_action_with_metadata("goal", &[], None, None);

        assert_eq!(selection.action, WorkspaceAction::Continue);
        assert_eq!(
            selection
                .tool_call_id
                .as_ref()
                .map(crate::contracts::tool_call_id::ToolCallId::as_str),
            Some("cli-source-call")
        );
    }
}

#[cfg(test)]
mod text_stream_tests {
    use super::*;
    use crate::brain::{AdapterId, ModelDecisionSource, ModelError, ProviderDecisionSource};
    use crate::task_lifecycle::{TaskState, TurnOutcome};
    use crate::tools::permission_policy::PermissionMode;
    use serde_json::Value;
    use std::cell::RefCell;
    use std::io::Cursor;
    use std::rc::Rc;

    #[path = "provider_loopback_tests.rs"]
    mod provider_loopback_tests;

    #[derive(Default)]
    struct TextDecisionCalls {
        metadata: usize,
        streaming: usize,
    }

    struct TextDecisionProbe {
        calls: Rc<RefCell<TextDecisionCalls>>,
        continue_after_text: bool,
    }

    fn text_decision(continue_after_text: bool) -> crate::contracts::goal_turn::DecisionSelection {
        crate::contracts::goal_turn::DecisionSelection {
            action: if continue_after_text {
                WorkspaceAction::Continue
            } else {
                WorkspaceAction::Complete {
                    result: "validated final action".to_owned(),
                }
            },
            tool_call_id: (!continue_after_text).then(|| {
                crate::contracts::tool_call_id::ToolCallId::parse("call_text_turn")
                    .expect("valid fixture call ID")
            }),
        }
    }

    impl BoundedDecisionSource for TextDecisionProbe {
        fn choose_action(
            &mut self,
            _goal: &str,
            _observations: &[WorkspaceObservation],
        ) -> WorkspaceAction {
            text_decision(self.continue_after_text).action
        }

        fn choose_action_with_metadata(
            &mut self,
            _goal: &str,
            _observations: &[WorkspaceObservation],
            _guidance: Option<&str>,
            _cancellation: Option<&AtomicBool>,
        ) -> crate::contracts::goal_turn::DecisionSelection {
            self.calls.borrow_mut().metadata += 1;
            text_decision(self.continue_after_text)
        }
    }

    impl ProviderDecisionSource for TextDecisionProbe {
        fn supports_text_deltas(&self) -> bool {
            true
        }

        fn choose_action_with_text_deltas(
            &mut self,
            _goal: &str,
            _observations: &[WorkspaceObservation],
            _guidance: Option<&str>,
            _cancellation: Option<&AtomicBool>,
            on_text: &mut dyn FnMut(String),
        ) -> Result<crate::contracts::goal_turn::DecisionSelection, ModelError> {
            self.calls.borrow_mut().streaming += 1;
            on_text("preview ".to_owned());
            on_text("text".to_owned());
            Ok(text_decision(self.continue_after_text))
        }
    }

    fn run_text_decision_turn_to_sink(
        stream_text_jsonl: bool,
        checkpoint_out: Option<&Path>,
        continue_after_text: bool,
        stdout: &mut dyn Write,
    ) -> (
        io::Result<TaskTurnRun>,
        TaskSession,
        uuid::Uuid,
        Rc<RefCell<TextDecisionCalls>>,
        crate::test_support::TempDir,
    ) {
        let calls = Rc::new(RefCell::new(TextDecisionCalls::default()));
        let model_source = ModelDecisionSource::from_source_for_test(
            AdapterId::new("cli-text-stream-test"),
            TextDecisionProbe {
                calls: Rc::clone(&calls),
                continue_after_text,
            },
        );
        let (run, session, task_id, workspace) = drive_text_source(
            model_source,
            stream_text_jsonl,
            checkpoint_out,
            continue_after_text,
            false,
            stdout,
        );
        (run, session, task_id, calls, workspace)
    }

    struct TestTaskOutput<'a> {
        stdout: &'a mut dyn Write,
        stderr: &'a mut dyn Write,
        usage_route: Option<(&'static str, &'a str)>,
        model_usage_jsonl: bool,
        task_start_event: bool,
        cancellation: Option<&'a AtomicBool>,
    }

    fn drive_text_source(
        model_source: ModelDecisionSource,
        stream_text_jsonl: bool,
        checkpoint_out: Option<&Path>,
        continue_after_text: bool,
        task_outcome_events: bool,
        stdout: &mut dyn Write,
    ) -> (
        io::Result<TaskTurnRun>,
        TaskSession,
        uuid::Uuid,
        crate::test_support::TempDir,
    ) {
        drive_text_source_to_outputs(
            model_source,
            stream_text_jsonl,
            checkpoint_out,
            continue_after_text,
            task_outcome_events,
            TestTaskOutput {
                stdout,
                stderr: &mut Vec::new(),
                usage_route: None,
                model_usage_jsonl: false,
                task_start_event: false,
                cancellation: None,
            },
        )
    }

    fn drive_text_source_to_outputs(
        model_source: ModelDecisionSource,
        stream_text_jsonl: bool,
        checkpoint_out: Option<&Path>,
        continue_after_text: bool,
        task_outcome_events: bool,
        outputs: TestTaskOutput<'_>,
    ) -> (
        io::Result<TaskTurnRun>,
        TaskSession,
        uuid::Uuid,
        crate::test_support::TempDir,
    ) {
        let workspace = crate::test_support::TempDir::with_prefix("krypper-cli-text-stream-");
        let mut session = TaskSession::new_in_workspace(workspace.path()).expect("bind workspace");
        let (task_id, turn_id) = {
            let task = session.create_task("render the provider preview");
            task.transition(TaskState::Running).expect("start task");
            let task_id = task.id();
            let turn_id = task.create_turn().expect("create turn");
            task.transition_turn(turn_id, TurnState::Running)
                .expect("start turn");
            (task_id, turn_id)
        };
        if stream_text_jsonl {
            assert!(model_source.supports_text_deltas());
        }
        let run = {
            let mut model_source_for_turn = None;
            let mut task_decision_source = Some(TaskDecisionSource::Single {
                source: model_source,
                selection: None,
            });
            let mut input = Cursor::new(Vec::<u8>::new());
            let mut writers = TaskOutput::new(outputs.stdout, outputs.stderr, true);
            let mut permission_gate = ActionPermissionGate::new(PermissionMode::Ask, false, None);

            run_task_turns(
                &mut session,
                BufReader::new(&mut input),
                &mut writers,
                &mut permission_gate,
                TaskTurnOptions {
                    task_id,
                    goal: "render the provider preview",
                    // A Continue at the end of the action budget is a failed
                    // turn; leave room for the accepted pause path exercised
                    // by the checkpoint regression below.
                    max_actions: if continue_after_text { 2 } else { 1 },
                    verified: false,
                    verify_files: &[],
                    checkpoint_out,
                    activity_jsonl: false,
                    stream_events_jsonl: true,
                    task_history_events: false,
                    history_start: None,
                    stream_text_jsonl,
                    task_start_event: outputs.task_start_event,
                    task_outcome_events,
                    model_usage_jsonl: outputs.model_usage_jsonl,
                    usage_route: outputs.usage_route,
                },
                TaskTurnSources {
                    turn_id,
                    model_source: &mut model_source_for_turn,
                    task_decision_source: &mut task_decision_source,
                    task_cancellation: outputs.cancellation,
                    initial_selection: None,
                },
            )
        };

        (run, session, task_id, workspace)
    }

    fn run_text_decision_turn(
        stream_text_jsonl: bool,
    ) -> (
        Vec<u8>,
        crate::harness::execution::GoalTurnResult,
        Rc<RefCell<TextDecisionCalls>>,
    ) {
        let mut stdout = Vec::new();
        let (run, _session, _task_id, calls, _workspace) =
            run_text_decision_turn_to_sink(stream_text_jsonl, None, false, &mut stdout);
        let run = run.expect("turn completes");
        let turn = run.turn_results.into_iter().next().unwrap();
        (stdout, turn, calls)
    }

    struct UsageProbe {
        report: Option<ModelTokenUsage>,
        following_report: Option<ModelTokenUsage>,
        ready: bool,
        continue_after_usage: bool,
        cancel_after_usage: Option<std::sync::Arc<AtomicBool>>,
    }
    impl BoundedDecisionSource for UsageProbe {
        fn choose_action(
            &mut self,
            _goal: &str,
            _observations: &[WorkspaceObservation],
        ) -> WorkspaceAction {
            if self.ready {
                self.report = self.following_report.take();
            }
            self.ready = true;
            if let Some(flag) = &self.cancel_after_usage {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            if std::mem::take(&mut self.continue_after_usage) {
                WorkspaceAction::Continue
            } else {
                WorkspaceAction::Complete {
                    result: "task done".to_owned(),
                }
            }
        }
    }
    impl ProviderDecisionSource for UsageProbe {
        fn supports_text_deltas(&self) -> bool {
            true
        }

        fn take_token_usage(&mut self) -> Option<ModelTokenUsage> {
            if self.ready {
                self.report.take()
            } else {
                None
            }
        }
    }

    fn continuing_usage_probe() -> ModelDecisionSource {
        ModelDecisionSource::from_source_for_test(
            AdapterId::new("usage-two-turns"),
            UsageProbe {
                report: Some(ModelTokenUsage {
                    prompt_tokens: Some(7),
                    ..ModelTokenUsage::default()
                }),
                following_report: Some(ModelTokenUsage {
                    completion_tokens: Some(0),
                    ..ModelTokenUsage::default()
                }),
                ready: false,
                continue_after_usage: true,
                cancel_after_usage: None,
            },
        )
    }

    #[test]
    fn continued_usage_turn_emits_a_start_before_its_own_final_report() {
        for (start, usage) in [(true, true), (true, false), (false, true), (false, false)] {
            let mut stdout = Vec::new();
            let (run, _, task_id, _) = drive_text_source_to_outputs(
                continuing_usage_probe(),
                false,
                None,
                true,
                true,
                TestTaskOutput {
                    stdout: &mut stdout,
                    stderr: &mut Vec::new(),
                    usage_route: usage.then_some(("groq", "model")),
                    model_usage_jsonl: false,
                    task_start_event: start,
                    cancellation: None,
                },
            );
            let run = run.unwrap();
            let mut reader = crate::streaming::JsonlEventReader::new(
                stdout.as_slice(),
                std::num::NonZeroUsize::new(4096).unwrap(),
            );
            let mut order = Vec::new();
            let mut starts = Vec::new();
            let mut reports = Vec::new();
            let mut sequence = 0;
            while let Some(envelope) = reader.next_event().unwrap() {
                sequence += 1;
                assert_eq!(envelope.sequence, sequence);
                match envelope.event {
                    StreamEvent::TurnStarted {
                        task_id: observed_task,
                        turn_id,
                    } => {
                        assert_eq!(observed_task, task_id.to_string());
                        starts.push(turn_id);
                        order.push("start");
                    }
                    StreamEvent::TaskModelUsageFinal {
                        task_id: observed_task,
                        turn_id,
                        prompt_tokens,
                        completion_tokens,
                        ..
                    } => {
                        assert_eq!(observed_task, task_id.to_string());
                        reports.push((turn_id, prompt_tokens, completion_tokens));
                        order.push("report");
                    }
                    StreamEvent::TaskOutcome {
                        turn_id, outcome, ..
                    } => {
                        assert_eq!(turn_id, run.turn_id.to_string());
                        assert_eq!(outcome, crate::streaming::TaskInvocationOutcome::Succeeded);
                        order.push("outcome");
                    }
                    _ => {}
                }
            }
            match (start, usage) {
                (true, true) => {
                    assert_eq!(order, ["start", "report", "start", "report", "outcome"]);
                    assert_eq!(starts, [reports[0].0.clone(), reports[1].0.clone()]);
                }
                (true, false) => assert_eq!(order, ["start", "outcome"]),
                (false, true) => assert_eq!(order, ["report", "report", "outcome"]),
                (false, false) => assert_eq!(order, ["outcome"]),
            }
            if usage {
                assert_ne!(reports[0].0, reports[1].0);
                assert_eq!(reports[1].0, run.turn_id.to_string());
                assert_eq!((reports[0].1, reports[0].2), (Some(7), None));
                assert_eq!((reports[1].1, reports[1].2), (None, Some(0)));
            }
        }
    }

    #[test]
    fn continued_usage_start_delivery_does_not_veto_execution() {
        struct FailingStart {
            partial: bool,
            tail_pending: bool,
            starts: usize,
            bytes: Vec<u8>,
        }

        impl Write for FailingStart {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if std::mem::take(&mut self.tail_pending) {
                    return Err(io::Error::other("interrupted continued-turn start"));
                }
                if serde_json::from_slice::<StreamEnvelope>(bytes)
                    .is_ok_and(|frame| matches!(frame.event, StreamEvent::TurnStarted { .. }))
                {
                    self.starts += 1;
                    if self.starts == 2 {
                        if self.partial {
                            self.tail_pending = true;
                            return self.bytes.write(&bytes[..7]);
                        }
                        return Err(io::Error::other("unsent continued-turn start"));
                    }
                }
                self.bytes.write(bytes)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        for partial in [false, true] {
            let mut stdout = FailingStart {
                partial,
                tail_pending: false,
                starts: 0,
                bytes: Vec::new(),
            };
            let (run, session, task, _) = drive_text_source_to_outputs(
                continuing_usage_probe(),
                false,
                None,
                true,
                true,
                TestTaskOutput {
                    stdout: &mut stdout,
                    stderr: &mut Vec::new(),
                    usage_route: Some(("groq", "model")),
                    model_usage_jsonl: false,
                    task_start_event: true,
                    cancellation: None,
                },
            );
            assert_eq!(stdout.starts, 2);
            assert_eq!(
                session.get_task(task).unwrap().state(),
                TaskState::Succeeded
            );
            let run = run.expect("the optional continued-turn boundary cannot veto the task");
            assert!(run.usage_delivery_error.is_some());
            let last_newline = stdout
                .bytes
                .iter()
                .rposition(|byte| *byte == b'\n')
                .unwrap();
            assert_eq!(
                stdout.bytes.len() - last_newline - 1,
                if partial { 7 } else { 0 }
            );
            let mut reader = crate::streaming::JsonlEventReader::new(
                &stdout.bytes[..=last_newline],
                std::num::NonZeroUsize::new(4096).unwrap(),
            );
            let mut kinds = Vec::new();
            let mut sequence = 0;
            while let Some(frame) = reader.next_event().unwrap() {
                sequence += 1;
                assert_eq!(frame.sequence, sequence);
                match frame.event {
                    StreamEvent::TurnStarted { .. } => kinds.push("start"),
                    StreamEvent::TaskModelUsageFinal { .. } => kinds.push("report"),
                    StreamEvent::TaskOutcome { outcome, .. } => {
                        assert_eq!(outcome, crate::streaming::TaskInvocationOutcome::Succeeded);
                        kinds.push("outcome");
                    }
                    _ => {}
                }
            }
            if partial {
                assert_eq!(kinds, ["start", "report"]);
            } else {
                assert_eq!(kinds, ["start", "report", "outcome"]);
            }
        }
    }

    #[test]
    fn task_model_usage_event_reports_only_opted_in_final_provider_counts() {
        let usage = ModelTokenUsage {
            prompt_tokens: Some(5),
            completion_tokens: Some(2),
            total_tokens: Some(7),
            cached_prompt_tokens: Some(0),
            reasoning_completion_tokens: Some(1),
        };
        for (route, report, diagnostic) in [
            (Some(("groq", "openai/gpt-oss-120b")), Some(usage), true),
            (Some(("groq", "openai/gpt-oss-120b")), None, false),
            (None, Some(usage), false),
        ] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let source = ModelDecisionSource::from_source_for_test(
                AdapterId::new("usage-fixture"),
                UsageProbe {
                    report,
                    following_report: None,
                    ready: false,
                    continue_after_usage: false,
                    cancel_after_usage: None,
                },
            );
            let (result, _, task_id, _) = drive_text_source_to_outputs(
                source,
                false,
                None,
                false,
                true,
                TestTaskOutput {
                    stdout: &mut stdout,
                    stderr: &mut stderr,
                    usage_route: route,
                    model_usage_jsonl: diagnostic,
                    task_start_event: false,
                    cancellation: None,
                },
            );
            let turn_id = result.unwrap().turn_id;
            let mut reader = crate::streaming::JsonlEventReader::new(
                stdout.as_slice(),
                std::num::NonZeroUsize::new(4096).unwrap(),
            );
            let mut samples = 0;
            let mut outcome_seen = false;
            while let Some(envelope) = reader.next_event().unwrap() {
                match envelope.event {
                    StreamEvent::TaskModelUsageFinal {
                        task_id: t,
                        turn_id: u,
                        provider,
                        model,
                        decision,
                        attempt,
                        prompt_tokens,
                        completion_tokens,
                        total_tokens,
                        cached_prompt_tokens,
                        reasoning_completion_tokens,
                    } => {
                        assert!(!outcome_seen);
                        samples += 1;
                        assert_eq!((t, u), (task_id.to_string(), turn_id.to_string()));
                        assert_eq!((provider.as_str(), model.as_str()), route.unwrap());
                        assert_eq!((decision, attempt), (1, 1));
                        assert_eq!(
                            (prompt_tokens, completion_tokens, total_tokens),
                            (Some(5), Some(2), Some(7))
                        );
                        assert_eq!(
                            (cached_prompt_tokens, reasoning_completion_tokens),
                            (Some(0), Some(1))
                        );
                    }
                    StreamEvent::TaskOutcome {
                        task_id: t,
                        turn_id: u,
                        outcome,
                    } => {
                        assert_eq!((t, u), (task_id.to_string(), turn_id.to_string()));
                        assert_eq!(outcome, crate::streaming::TaskInvocationOutcome::Succeeded);
                        outcome_seen = true;
                    }
                    _ => {}
                }
            }
            assert_eq!(samples, usize::from(route.is_some() && report.is_some()));
            assert!(outcome_seen);
            let stderr = String::from_utf8(stderr).unwrap();
            let lines: Vec<_> = stderr
                .lines()
                .filter_map(|s| s.strip_prefix("KRYPPER_MODEL_USAGE "))
                .collect();
            assert_eq!(lines.len(), usize::from(diagnostic));
            if let Some(line) = lines.first() {
                let event: Value = serde_json::from_str(line).unwrap();
                assert_eq!(event["total_tokens"], 7);
                assert_eq!(event["cached_prompt_tokens"], 0);
            }
        }
    }

    #[test]
    fn cli_text_stream_emits_ordered_jsonl_and_keeps_the_validated_action() {
        let (stdout, turn, calls) = run_text_decision_turn(true);
        let events: Vec<Value> = String::from_utf8(stdout)
            .expect("UTF-8 JSONL")
            .lines()
            .map(|line| serde_json::from_str(line).expect("JSONL envelope"))
            .collect();

        assert_eq!(events[0]["version"], 1);
        assert_eq!(events[0]["sequence"], 1);
        assert_eq!(events[0]["type"], "text_delta");
        assert_eq!(events[0]["item_id"], "decision-1");
        assert_eq!(events[0]["text"], "preview ");
        assert_eq!(events[1]["sequence"], 2);
        assert_eq!(events[1]["type"], "text_delta");
        assert_eq!(events[1]["item_id"], "decision-1");
        assert_eq!(events[1]["text"], "text");
        assert!(events.iter().any(|event| {
            event["type"] == "activity_position_updated" && event["sequence"] == 3
        }));
        assert!(events
            .windows(2)
            .all(|pair| { pair[0]["sequence"].as_u64() < pair[1]["sequence"].as_u64() }));
        assert_eq!(
            turn.outcome(),
            Some(&TurnOutcome::Success {
                result: "validated final action".to_owned()
            })
        );
        assert_eq!(
            calls.borrow().streaming,
            1,
            "one provider decision produces all text chunks and the action"
        );
        assert_eq!(calls.borrow().metadata, 0);
    }

    #[test]
    fn cli_json_without_text_stream_keeps_provider_deltas_out_of_the_output() {
        let (stdout, turn, calls) = run_text_decision_turn(false);
        let events: Vec<Value> = String::from_utf8(stdout)
            .expect("UTF-8 JSONL")
            .lines()
            .map(|line| serde_json::from_str(line).expect("JSONL envelope"))
            .collect();

        assert!(events.iter().all(|event| event["type"] != "text_delta"));
        assert_eq!(
            turn.outcome(),
            Some(&TurnOutcome::Success {
                result: "validated final action".to_owned()
            })
        );
        assert_eq!(calls.borrow().metadata, 1);
        assert_eq!(calls.borrow().streaming, 0);
    }

    #[test]
    fn task_model_usage_reports_available_counts_for_a_cancelled_decision() {
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let source = ModelDecisionSource::from_source_for_test(
            AdapterId::new("usage-cancellation"),
            UsageProbe {
                report: Some(ModelTokenUsage {
                    prompt_tokens: Some(3),
                    ..ModelTokenUsage::default()
                }),
                following_report: None,
                ready: false,
                continue_after_usage: false,
                cancel_after_usage: Some(flag.clone()),
            },
        );
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let (result, session, task, _) = drive_text_source_to_outputs(
            source,
            false,
            None,
            false,
            true,
            TestTaskOutput {
                stdout: &mut stdout,
                stderr: &mut stderr,
                usage_route: Some(("groq", "model")),
                model_usage_jsonl: true,
                task_start_event: false,
                cancellation: Some(flag.as_ref()),
            },
        );
        let turn_id = result.unwrap().turn_id;
        assert_eq!(
            session.get_task(task).unwrap().state(),
            TaskState::Cancelled
        );
        let mut reader = crate::streaming::JsonlEventReader::new(
            stdout.as_slice(),
            std::num::NonZeroUsize::new(4096).unwrap(),
        );
        assert!(matches!(
            reader.next_event().unwrap().unwrap().event,
            StreamEvent::TaskModelUsageFinal { prompt_tokens: Some(3), turn_id: id, .. }
                if id == turn_id.to_string()
        ));
        let mut outcome = None;
        while let Some(event) = reader.next_event().unwrap() {
            if let StreamEvent::TaskOutcome { outcome: last, .. } = event.event {
                outcome = Some(last);
            }
        }
        assert_eq!(
            outcome,
            Some(crate::streaming::TaskInvocationOutcome::Cancelled)
        );
        assert!(!String::from_utf8(stderr)
            .unwrap()
            .contains("KRYPPER_MODEL_USAGE "));
    }

    #[derive(Default)]
    struct UsageTransientWriter {
        failed: bool,
        bytes: Vec<u8>,
    }
    impl Write for UsageTransientWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if !std::mem::replace(&mut self.failed, true) {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "advisory writer unavailable",
                ));
            }
            self.bytes.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn task_model_usage_unsent_does_not_stop_the_next_turn_or_terminal_outcome() {
        let source = ModelDecisionSource::from_source_for_test(
            AdapterId::new("usage-transient"),
            UsageProbe {
                report: Some(ModelTokenUsage {
                    prompt_tokens: Some(4),
                    ..ModelTokenUsage::default()
                }),
                following_report: None,
                ready: false,
                continue_after_usage: true,
                cancel_after_usage: None,
            },
        );
        let mut stdout = UsageTransientWriter::default();
        let (result, session, task, _) = drive_text_source_to_outputs(
            source,
            false,
            None,
            true,
            true,
            TestTaskOutput {
                stdout: &mut stdout,
                stderr: &mut Vec::new(),
                usage_route: Some(("groq", "model")),
                model_usage_jsonl: false,
                task_start_event: false,
                cancellation: None,
            },
        );
        let run = result.expect("the optional event cannot veto the task result");
        assert!(run
            .usage_delivery_error
            .as_ref()
            .unwrap()
            .to_string()
            .contains("advisory writer unavailable"));
        assert_eq!(
            session.get_task(task).unwrap().state(),
            TaskState::Succeeded
        );
        let mut reader = crate::streaming::JsonlEventReader::new(
            stdout.bytes.as_slice(),
            std::num::NonZeroUsize::new(4096).unwrap(),
        );
        let mut previous = 0;
        let mut outcome = None;
        while let Some(event) = reader.next_event().unwrap() {
            assert_eq!(event.sequence, previous + 1);
            previous = event.sequence;
            match event.event {
                StreamEvent::TaskModelUsageFinal { .. } => {
                    panic!("unsent telemetry must not replay")
                }
                StreamEvent::TaskOutcome { outcome: last, .. } => outcome = Some(last),
                _ => {}
            }
        }
        assert_eq!(
            outcome,
            Some(crate::streaming::TaskInvocationOutcome::Succeeded)
        );
    }

    #[test]
    fn task_model_usage_partial_frame_is_not_followed_by_other_events() {
        struct PartialWriter {
            bytes: Vec<u8>,
            writes: usize,
        }
        impl Write for PartialWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.writes += 1;
                match self.writes {
                    1 => self.bytes.write(&bytes[..bytes.len().min(7)]),
                    2 => Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "usage frame interrupted",
                    )),
                    _ => self.bytes.write(bytes),
                }
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let source = ModelDecisionSource::from_source_for_test(
            AdapterId::new("usage-partial"),
            UsageProbe {
                report: Some(ModelTokenUsage {
                    prompt_tokens: Some(4),
                    ..ModelTokenUsage::default()
                }),
                following_report: None,
                ready: false,
                continue_after_usage: true,
                cancel_after_usage: None,
            },
        );
        let mut stdout = PartialWriter {
            bytes: Vec::new(),
            writes: 0,
        };
        let (result, session, task, _) = drive_text_source_to_outputs(
            source,
            false,
            None,
            true,
            true,
            TestTaskOutput {
                stdout: &mut stdout,
                stderr: &mut Vec::new(),
                usage_route: Some(("groq", "model")),
                model_usage_jsonl: false,
                task_start_event: false,
                cancellation: None,
            },
        );
        let run = result.expect("a partial advisory frame cannot veto the task result");
        assert!(run
            .usage_delivery_error
            .as_ref()
            .unwrap()
            .to_string()
            .contains("usage frame interrupted"));
        assert_eq!(run.turn_results.len(), 2);
        assert!(usage_test_task_report(&run, &session, task).contains("Task outcome: succeeded"));
        assert_eq!(
            session.get_task(task).unwrap().state(),
            TaskState::Succeeded
        );
        assert_eq!(stdout.writes, 2);
        assert_eq!(stdout.bytes.len(), 7);
        assert!(!stdout.bytes.contains(&b'\n'));
    }

    fn usage_test_task_report(
        run: &TaskTurnRun,
        session: &TaskSession,
        task: uuid::Uuid,
    ) -> String {
        let mut report = Vec::new();
        super::super::report::write_task_report(
            &mut report,
            session,
            task,
            run.turn_id,
            super::super::report::TaskReport {
                turn_results: &run.turn_results,
                paused_checkpoint: run.paused_checkpoint.as_deref(),
                verified_report: run.verified_report.as_ref(),
                actions_taken: run.actions_taken,
                max_actions: 2,
            },
        )
        .unwrap();
        String::from_utf8(report).unwrap()
    }

    #[test]
    fn task_model_usage_failure_retains_the_normal_pause_confirmation() {
        let root = crate::test_support::TempDir::with_prefix("krypper-usage-report-");
        let checkpoint = root.path().join("paused.json");
        let source = ModelDecisionSource::from_source_for_test(
            AdapterId::new("usage-pause-report"),
            UsageProbe {
                report: Some(ModelTokenUsage {
                    prompt_tokens: Some(4),
                    ..ModelTokenUsage::default()
                }),
                following_report: None,
                ready: false,
                continue_after_usage: true,
                cancel_after_usage: None,
            },
        );
        let (result, session, task, _) = drive_text_source_to_outputs(
            source,
            false,
            Some(&checkpoint),
            true,
            false,
            TestTaskOutput {
                stdout: &mut UsageTransientWriter::default(),
                stderr: &mut Vec::new(),
                usage_route: Some(("groq", "model")),
                model_usage_jsonl: false,
                task_start_event: false,
                cancellation: None,
            },
        );
        let run = result.expect("the advisory failure must preserve the pause report");
        assert!(run.usage_delivery_error.is_some());
        let report = usage_test_task_report(&run, &session, task);
        assert!(report.contains("Task outcome: paused (still running)"));
        assert!(report.contains("Checkpoint saved:"));
        assert!(checkpoint.is_file());
    }

    struct BrokenJsonlWriter {
        writes: usize,
    }
    impl Write for BrokenJsonlWriter {
        fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
            self.writes += 1;
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "JSONL consumer disconnected",
            ))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn task_model_usage_delivery_failure_preserves_success_and_pause_checkpoint() {
        for accepted_pause in [false, true] {
            let root = crate::test_support::TempDir::with_prefix("krypper-usage-checkpoint-");
            let checkpoint = root.path().join("paused.json");
            let mut stdout = BrokenJsonlWriter { writes: 0 };
            let mut stderr = Vec::new();
            let source = ModelDecisionSource::from_source_for_test(
                AdapterId::new("usage-fixture"),
                UsageProbe {
                    report: Some(ModelTokenUsage {
                        prompt_tokens: Some(3),
                        ..ModelTokenUsage::default()
                    }),
                    following_report: None,
                    ready: false,
                    continue_after_usage: accepted_pause,
                    cancel_after_usage: None,
                },
            );
            let (result, session, task, workspace) = drive_text_source_to_outputs(
                source,
                false,
                accepted_pause.then_some(checkpoint.as_path()),
                accepted_pause,
                true,
                TestTaskOutput {
                    stdout: &mut stdout,
                    stderr: &mut stderr,
                    usage_route: Some(("groq", "model")),
                    model_usage_jsonl: true,
                    task_start_event: false,
                    cancellation: None,
                },
            );
            let error = result
                .err()
                .expect("usage output failure remains visible to the caller");
            assert!(error.to_string().contains("JSONL consumer disconnected"));
            let diagnostic = String::from_utf8(stderr).unwrap();
            assert_eq!(diagnostic.matches("KRYPPER_MODEL_USAGE ").count(), 1);
            assert!(stdout.writes >= 1);
            let state = session.get_task(task).unwrap().state();
            if accepted_pause {
                assert_eq!(state, TaskState::Running);
                let bytes = std::fs::read(&checkpoint).expect("accepted pause is saved");
                let restored =
                    TaskSession::restore_checkpoint_in_workspace(&bytes, workspace.path()).unwrap();
                assert!(restored.get_task(task).is_some());
            } else {
                assert_eq!(state, TaskState::Succeeded);
                assert!(!checkpoint.exists());
            }
        }
    }

    #[test]
    fn cli_text_stream_records_writer_failure_suppresses_later_deltas_and_keeps_action() {
        let mut stdout = BrokenJsonlWriter { writes: 0 };
        let (run, session, task_id, calls, _workspace) =
            run_text_decision_turn_to_sink(true, None, false, &mut stdout);
        let error = match run {
            Err(error) => error,
            Ok(_) => panic!("a broken JSONL writer must be returned to the caller"),
        };

        assert!(error.to_string().contains("JSONL consumer disconnected"));
        assert_eq!(
            stdout.writes, 2,
            "one text event, then one metadata attempt"
        );
        assert_eq!(calls.borrow().streaming, 1);
        assert_eq!(
            session
                .get_task(task_id)
                .expect("task remains recorded")
                .state(),
            TaskState::Succeeded,
            "the final validated action still completed the turn"
        );
    }

    #[test]
    fn cli_text_stream_saves_pause_checkpoint_before_returning_writer_failure() {
        let checkpoint_dir =
            crate::test_support::TempDir::with_prefix("krypper-cli-text-checkpoint-");
        let checkpoint_path = checkpoint_dir.path().join("paused-task.json");
        let mut stdout = BrokenJsonlWriter { writes: 0 };
        let (run, session, task_id, calls, workspace) =
            run_text_decision_turn_to_sink(true, Some(&checkpoint_path), true, &mut stdout);
        let error = match run {
            Err(error) => error,
            Ok(_) => panic!("a broken JSONL writer must be returned to the caller"),
        };

        assert!(
            error.to_string().contains("JSONL consumer disconnected"),
            "{error}"
        );
        assert_eq!(calls.borrow().streaming, 1);
        assert_eq!(
            session
                .get_task(task_id)
                .expect("task remains recorded")
                .state(),
            TaskState::Running,
            "Continue should leave the task ready to resume"
        );
        let checkpoint = std::fs::read(&checkpoint_path)
            .expect("accepted pause checkpoint is written before the output error returns");
        let restored = TaskSession::restore_checkpoint_in_workspace(&checkpoint, workspace.path())
            .expect("saved pause checkpoint remains valid and restorable");
        assert!(restored.get_task(task_id).is_some());
    }
}
