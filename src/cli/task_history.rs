//! Local, read-only transport for metadata pages from an immutable checkpoint.

use super::checkpoint_files::read_regular_task_checkpoint;
use super::help::usage_error;
use crate::streaming::{read_checkpoint_history_page, MAX_HISTORY_PAGE_PER_LOG};
use crate::task_lifecycle::{TaskHistoryTransition, TaskSession, TurnActivitySummary};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::Serialize;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::Path;

pub(super) const USAGE: &str =
    "usage: krypper task-history [-h] CHECKPOINT [--limit N] [--after CURSOR]";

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
        writeln!(output, "Read a bounded JSON page from a saved checkpoint in the current workspace. No actions are run.")?;
        return Ok(0);
    }
    let Some((path, rest)) = arguments.split_first() else {
        return usage_error(error, Some("task-history"), "checkpoint path is required");
    };
    let mut limit = None;
    let mut after = None;
    for pair in rest.chunks(2) {
        match pair {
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
                    "expected --limit N or --after CURSOR once",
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
    let mut next = [0; CURSOR_BYTES];
    next[0] = VERSION;
    next[1..33].copy_from_slice(digest.as_ref());
    next[33..41].copy_from_slice(&page.next.lifecycle_position().to_be_bytes());
    next[41..49].copy_from_slice(&page.next.activity_position().to_be_bytes());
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
        next_cursor: URL_SAFE_NO_PAD.encode(next),
        has_more: page.has_more,
    };
    serde_json::to_writer(&mut *output, &page).map_err(io::Error::other)?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(0)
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
    match value {
        TurnActivitySummary::ProcessFinished { .. } => "process_finished",
        TurnActivitySummary::OfflineCargoTestFinished { .. } => "offline_cargo_test_finished",
        TurnActivitySummary::OfflineReadOnlyExecFinished { .. } => {
            "offline_read_only_exec_finished"
        }
        TurnActivitySummary::FileRead { .. } => "file_read",
        TurnActivitySummary::FileRangeRead { .. } => "file_range_read",
        TurnActivitySummary::DirectoryCreated => "directory_created",
        TurnActivitySummary::FileCreated { .. } => "file_created",
        TurnActivitySummary::TextReplaced { .. } => "text_replaced",
        TurnActivitySummary::DirectoryListed { .. } => "directory_listed",
        TurnActivitySummary::TextSearched { .. } => "text_searched",
        TurnActivitySummary::TreeTextSearched { .. } => "tree_text_searched",
        TurnActivitySummary::Completed => "completed",
        TurnActivitySummary::ExtensionCompleted => "extension_completed",
        TurnActivitySummary::Continued => "continued",
        TurnActivitySummary::BudgetExhausted { .. } => "budget_exhausted",
        TurnActivitySummary::Cancelled => "cancelled",
        TurnActivitySummary::ActionFailed { .. } => "action_failed",
    }
}
