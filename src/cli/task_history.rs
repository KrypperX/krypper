//! Local, read-only transport for metadata and event pages from a checkpoint.

use super::checkpoint_files::read_regular_task_checkpoint;
use super::help::usage_error;
use crate::streaming::{
    emit_task_history_page, read_checkpoint_history_page, EventSink, StreamEmitter, StreamEnvelope,
    MAX_HISTORY_PAGE_PER_LOG,
};
use crate::task_lifecycle::{TaskHistoryTransition, TaskSession, TurnActivitySummary};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::Serialize;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::Path;

pub(super) const USAGE: &str =
    "usage: krypper task-history [-h] CHECKPOINT [--format snapshot|events] [--limit N] [--after CURSOR]";

// One version byte, a checkpoint digest, and two big-endian positions.
const CURSOR_BYTES: usize = 1 + 32 + 8 + 8;
const CURSOR_TEXT_BYTES: usize = 66;
const VERSION: u8 = 1;

pub(super) fn run(
    arguments: &[OsString],
    output: &mut dyn Write,
    error: &mut dyn Write,
) -> io::Result<i32> {
    if arguments.len() == 1 && (arguments[0] == "-h" || arguments[0] == "--help") {
        writeln!(output, "{USAGE}")?;
        writeln!(output, "Read a bounded page from a saved checkpoint in the current workspace. No actions are run.")?;
        writeln!(
            output,
            "  --format snapshot  return lifecycle/activity metadata (default)"
        )?;
        writeln!(
            output,
            "  --format events    return versioned TaskSession history events"
        )?;
        writeln!(
            output,
            "  --limit N           return at most N records from each history (1–128)"
        )?;
        writeln!(
            output,
            "  --after CURSOR      continue from a cursor for these checkpoint bytes"
        )?;
        return Ok(0);
    }
    let Some((path, rest)) = arguments.split_first() else {
        return usage_error(error, Some("task-history"), "checkpoint path is required");
    };
    let mut format = None;
    let mut limit = None;
    let mut after = None;
    for pair in rest.chunks(2) {
        match pair {
            [option, value] if option == "--format" && format.is_none() => {
                format = match value.to_str() {
                    Some("snapshot") => Some(OutputFormat::Snapshot),
                    Some("events") => Some(OutputFormat::Events),
                    _ => {
                        return usage_error(
                            error,
                            Some("task-history"),
                            "format must be snapshot or events",
                        )
                    }
                };
            }
            [option, value] if option == "--limit" && limit.is_none() => {
                limit = value
                    .to_str()
                    .and_then(|value| value.parse::<usize>().ok())
                    .filter(|value| (1..=MAX_HISTORY_PAGE_PER_LOG).contains(value));
                if limit.is_none() {
                    return usage_error(
                        error,
                        Some("task-history"),
                        "page limit must be 1 through 128",
                    );
                }
            }
            [option, value] if option == "--after" && after.is_none() => {
                after = value.to_str().and_then(decode_cursor);
                if after.is_none() {
                    return usage_error(
                        error,
                        Some("task-history"),
                        "invalid checkpoint history cursor",
                    );
                }
            }
            _ => {
                return usage_error(
                    error,
                    Some("task-history"),
                    "expected --format FORMAT, --limit N, or --after CURSOR once",
                )
            }
        }
    }
    let bytes = read_regular_task_checkpoint(Path::new(path))?;
    let digest = ring::digest::digest(&ring::digest::SHA256, &bytes);
    let position = match after {
        Some(after) if digest.as_ref() != &after[1..33] => {
            return usage_error(
                error,
                Some("task-history"),
                "cursor expired: checkpoint changed; start without --after",
            );
        }
        Some(after) => (
            u64::from_be_bytes(after[33..41].try_into().map_err(io::Error::other)?),
            u64::from_be_bytes(after[41..49].try_into().map_err(io::Error::other)?),
        ),
        None => (0, 0),
    };
    let session = TaskSession::restore_checkpoint(&bytes).map_err(io::Error::other)?;
    let [task] = session.list_tasks() else {
        return usage_error(
            error,
            Some("task-history"),
            "checkpoint must contain exactly one task",
        );
    };
    let page = read_checkpoint_history_page(
        &session,
        task.id(),
        position,
        limit.unwrap_or(MAX_HISTORY_PAGE_PER_LOG),
    )
    .map_err(io::Error::other)?;
    let format = format.unwrap_or_default();
    let mut next = [0; CURSOR_BYTES];
    next[0] = VERSION;
    next[1..33].copy_from_slice(digest.as_ref());
    next[33..41].copy_from_slice(&page.next.lifecycle_position().to_be_bytes());
    next[41..49].copy_from_slice(&page.next.activity_position().to_be_bytes());
    let next_cursor = URL_SAFE_NO_PAD.encode(next);
    if format == OutputFormat::Events {
        let mut emitter = StreamEmitter::new(CollectingEventSink::default());
        emit_task_history_page(&page, &mut emitter).map_err(|error| {
            io::Error::other(format!("failed to project checkpoint history: {error:?}"))
        })?;
        let response = EventPageView {
            version: VERSION,
            format: "events",
            task_id: task.id().to_string(),
            task_state: task.state().as_str(),
            events: emitter.into_inner().events,
            next_cursor,
            has_more: page.has_more,
        };
        serde_json::to_writer(&mut *output, &response).map_err(io::Error::other)?;
        output.write_all(b"\n")?;
        output.flush()?;
        return Ok(0);
    }

    let page = View {
        version: VERSION,
        task_id: task.id().to_string(),
        task_state: task.state().as_str(),
        lifecycle: page
            .lifecycle
            .iter()
            .map(|event| Lifecycle {
                position: event.sequence(),
                transition: match event.transition() {
                    TaskHistoryTransition::Task {
                        previous_state,
                        new_state,
                    } => Transition::Task {
                        from: previous_state.as_str(),
                        to: new_state.as_str(),
                    },
                    TaskHistoryTransition::TurnCreated {
                        turn_id,
                        initial_state,
                    } => Transition::TurnCreated {
                        turn_id: turn_id.to_string(),
                        state: initial_state.as_str(),
                    },
                    TaskHistoryTransition::Turn {
                        turn_id,
                        previous_state,
                        new_state,
                    } => Transition::Turn {
                        turn_id: turn_id.to_string(),
                        from: previous_state.as_str(),
                        to: new_state.as_str(),
                    },
                },
            })
            .collect(),
        activity: page
            .activity
            .iter()
            .map(|event| Activity {
                position: event.sequence(),
                turn_id: event.turn_id().to_string(),
                kind: activity_kind(event.summary()),
            })
            .collect(),
        next_cursor,
        has_more: page.has_more,
    };
    serde_json::to_writer(&mut *output, &page).map_err(io::Error::other)?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(0)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum OutputFormat {
    #[default]
    Snapshot,
    Events,
}

#[derive(Default)]
struct CollectingEventSink {
    events: Vec<StreamEnvelope>,
}

impl EventSink for CollectingEventSink {
    type Error = std::convert::Infallible;

    fn send(&mut self, event: &StreamEnvelope) -> Result<(), Self::Error> {
        self.events.push(event.clone());
        Ok(())
    }
}

fn decode_cursor(value: &str) -> Option<[u8; CURSOR_BYTES]> {
    if value.len() != CURSOR_TEXT_BYTES {
        return None;
    }
    let bytes: [u8; CURSOR_BYTES] = URL_SAFE_NO_PAD.decode(value).ok()?.try_into().ok()?;
    (bytes[0] == VERSION).then_some(bytes)
}

#[derive(Serialize)]
struct View {
    version: u8,
    task_id: String,
    task_state: &'static str,
    lifecycle: Vec<Lifecycle>,
    activity: Vec<Activity>,
    next_cursor: String,
    has_more: bool,
}

#[derive(Serialize)]
struct EventPageView {
    version: u8,
    format: &'static str,
    task_id: String,
    task_state: &'static str,
    events: Vec<StreamEnvelope>,
    next_cursor: String,
    has_more: bool,
}

#[derive(Serialize)]
struct Lifecycle {
    position: u64,
    #[serde(flatten)]
    transition: Transition,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Transition {
    Task {
        from: &'static str,
        to: &'static str,
    },
    TurnCreated {
        turn_id: String,
        state: &'static str,
    },
    Turn {
        turn_id: String,
        from: &'static str,
        to: &'static str,
    },
}

#[derive(Serialize)]
struct Activity {
    position: u64,
    turn_id: String,
    kind: &'static str,
}

fn activity_kind(value: TurnActivitySummary) -> &'static str {
    value.kind().as_str()
}
