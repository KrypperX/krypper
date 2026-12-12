//! Local, read-only transport for metadata and event pages from a checkpoint.

use super::checkpoint_files::read_regular_task_checkpoint;
use super::help::usage_error;
use crate::streaming::{
    emit_task_history_page, history_cursor_at_validated_positions, project_task_activity_event,
    project_task_lifecycle_event, read_checkpoint_history_page, EventSink, StreamEmitter,
    StreamEnvelope, StreamEvent, TaskHistoryCursor, TaskHistoryReadError, MAX_HISTORY_PAGE_PER_LOG,
};
use crate::task_lifecycle::{TaskHistoryTransition, TaskSession, TurnActivitySummary};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ring::digest::{Context, SHA256};
use serde::Serialize;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::Path;
use uuid::Uuid;

pub(super) const USAGE: &str =
    "usage: rejentt task-history [-h] CHECKPOINT [--format snapshot|events] [--limit N] [--after CURSOR] [--cursor-errors json]";

// V1 binds a checkpoint digest and positions; v2 binds session/task IDs,
// independent positions, and an acknowledged projected-history digest.
const CURSOR_V1_BYTES: usize = 1 + 32 + 8 + 8;
const CURSOR_V1_TEXT_BYTES: usize = 66;
const CURSOR_V2_BYTES: usize = 1 + 16 + 16 + 8 + 8 + 32;
const CURSOR_V2_TEXT_BYTES: usize = 108;
const CURSOR_V1_VERSION: u8 = 1;
const CURSOR_V2_VERSION: u8 = 2;
// The projected event schema version is part of every v2 prefix fingerprint.
const PAGE_VERSION: u8 = 1;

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
            "  --after CURSOR      continue from an acknowledged history cursor"
        )?;
        writeln!(
            output,
            "  --cursor-errors json  write a typed cursor rejection to stderr"
        )?;
        return Ok(0);
    }
    let Some((path, rest)) = arguments.split_first() else {
        return usage_error(error, Some("task-history"), "checkpoint path is required");
    };
    let mut format = None;
    let mut limit = None;
    let mut after_arg = None;
    let mut cursor_errors_json = false;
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
            [option, value] if option == "--after" && after_arg.is_none() => {
                after_arg = Some(value);
            }
            [option, value] if option == "--cursor-errors" && !cursor_errors_json => {
                if value != "json" {
                    return usage_error(
                        error,
                        Some("task-history"),
                        "cursor errors format must be json",
                    );
                }
                cursor_errors_json = true;
            }
            _ => return usage_error(
                error,
                Some("task-history"),
                "expected --format FORMAT, --limit N, --after CURSOR, or --cursor-errors json once",
            ),
        }
    }
    let after = match after_arg {
        Some(raw) => match raw.to_str().and_then(decode_cursor) {
            Some(decoded) => Some(decoded),
            None => return cursor_error(error, cursor_errors_json, CursorErrorCode::InvalidCursor),
        },
        None => None,
    };
    let bytes = read_regular_task_checkpoint(Path::new(path))?;
    let session = TaskSession::restore_checkpoint(&bytes).map_err(io::Error::other)?;
    let [task] = session.list_tasks() else {
        return usage_error(
            error,
            Some("task-history"),
            "checkpoint must contain exactly one task",
        );
    };
    let positions = match after {
        Some(DecodedCursor::CheckpointV1 {
            checkpoint_digest: expected_digest,
            lifecycle_position,
            activity_position,
        }) => {
            let actual_digest = ring::digest::digest(&SHA256, &bytes);
            if actual_digest.as_ref() != expected_digest.as_ref() {
                return cursor_error(error, cursor_errors_json, CursorErrorCode::ExpiredCursor);
            }
            (lifecycle_position, activity_position)
        }
        Some(DecodedCursor::HistoryPrefixV2 {
            session_id,
            task_id,
            lifecycle_position,
            activity_position,
            prefix_digest,
        }) => {
            if session.id() != session_id || task.id() != task_id {
                return cursor_error(error, cursor_errors_json, CursorErrorCode::ExpiredCursor);
            }
            let positions = (lifecycle_position, activity_position);
            if !history_prefix_digest_matches(&session, task.id(), positions, prefix_digest) {
                return cursor_error(error, cursor_errors_json, CursorErrorCode::ExpiredCursor);
            }
            positions
        }
        None => (0, 0),
    };
    let page = match read_checkpoint_history_page(
        &session,
        task.id(),
        positions,
        limit.unwrap_or(MAX_HISTORY_PAGE_PER_LOG),
    ) {
        Ok(page) => page,
        Err(TaskHistoryReadError::PositionAhead) if after.is_some() => {
            return cursor_error(error, cursor_errors_json, CursorErrorCode::ExpiredCursor);
        }
        Err(cause) => return Err(io::Error::other(cause)),
    };
    let format = format.unwrap_or_default();
    let next_positions = (
        page.next.lifecycle_position(),
        page.next.activity_position(),
    );
    let Some(prefix_digest) = history_prefix_digest(&session, task.id(), next_positions) else {
        return Err(io::Error::other("could not fingerprint task history page"));
    };
    let next_cursor = encode_v2_cursor(session.id(), task.id(), next_positions, prefix_digest);
    if format == OutputFormat::Events {
        let mut emitter = StreamEmitter::new(CollectingEventSink::default());
        emit_task_history_page(&page, &mut emitter).map_err(|error| {
            io::Error::other(format!("failed to project checkpoint history: {error:?}"))
        })?;
        let response = EventPageView {
            version: PAGE_VERSION,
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
        version: PAGE_VERSION,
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

#[derive(Clone, Copy)]
enum DecodedCursor {
    CheckpointV1 {
        checkpoint_digest: [u8; 32],
        lifecycle_position: u64,
        activity_position: u64,
    },
    HistoryPrefixV2 {
        session_id: Uuid,
        task_id: Uuid,
        lifecycle_position: u64,
        activity_position: u64,
        prefix_digest: [u8; 32],
    },
}

fn decode_cursor(value: &str) -> Option<DecodedCursor> {
    if value.len() != CURSOR_V1_TEXT_BYTES && value.len() != CURSOR_V2_TEXT_BYTES {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(value).ok()?;
    match (bytes.first().copied()?, bytes.len()) {
        (CURSOR_V1_VERSION, CURSOR_V1_BYTES) => Some(DecodedCursor::CheckpointV1 {
            checkpoint_digest: bytes[1..33].try_into().ok()?,
            lifecycle_position: u64::from_be_bytes(bytes[33..41].try_into().ok()?),
            activity_position: u64::from_be_bytes(bytes[41..49].try_into().ok()?),
        }),
        (CURSOR_V2_VERSION, CURSOR_V2_BYTES) => Some(DecodedCursor::HistoryPrefixV2 {
            session_id: Uuid::from_slice(&bytes[1..17]).ok()?,
            task_id: Uuid::from_slice(&bytes[17..33]).ok()?,
            lifecycle_position: u64::from_be_bytes(bytes[33..41].try_into().ok()?),
            activity_position: u64::from_be_bytes(bytes[41..49].try_into().ok()?),
            prefix_digest: bytes[49..81].try_into().ok()?,
        }),
        _ => None,
    }
}

fn encode_v2_cursor(
    session_id: Uuid,
    task_id: Uuid,
    positions: (u64, u64),
    prefix_digest: [u8; 32],
) -> String {
    let mut cursor = [0; CURSOR_V2_BYTES];
    cursor[0] = CURSOR_V2_VERSION;
    cursor[1..17].copy_from_slice(session_id.as_bytes());
    cursor[17..33].copy_from_slice(task_id.as_bytes());
    cursor[33..41].copy_from_slice(&positions.0.to_be_bytes());
    cursor[41..49].copy_from_slice(&positions.1.to_be_bytes());
    cursor[49..81].copy_from_slice(&prefix_digest);
    URL_SAFE_NO_PAD.encode(cursor)
}

pub(super) fn live_cursor_from_saved_prefix(
    value: &str,
    session: &TaskSession,
    expected_task: Uuid,
    saved_cursor: TaskHistoryCursor,
) -> Result<crate::streaming::TaskHistoryCursor, CursorErrorCode> {
    let Some(DecodedCursor::HistoryPrefixV2 {
        session_id,
        task_id,
        lifecycle_position,
        activity_position,
        prefix_digest,
    }) = decode_cursor(value)
    else {
        return Err(CursorErrorCode::InvalidCursor);
    };
    // Never acknowledge records from the fresh turn created during resume.
    if session.id() != session_id
        || expected_task != task_id
        || lifecycle_position > saved_cursor.lifecycle_position()
        || activity_position > saved_cursor.activity_position()
        || !history_prefix_digest_matches(
            session,
            task_id,
            (lifecycle_position, activity_position),
            prefix_digest,
        )
    {
        return Err(CursorErrorCode::ExpiredCursor);
    }
    Ok(history_cursor_at_validated_positions(
        session,
        task_id,
        (lifecycle_position, activity_position),
    ))
}

fn history_prefix_digest(
    session: &TaskSession,
    task_id: Uuid,
    positions: (u64, u64),
) -> Option<[u8; 32]> {
    history_prefix_digest_with_identity(session, task_id, positions, "rejentt")
}

fn legacy_history_prefix_digest(
    session: &TaskSession,
    task_id: Uuid,
    positions: (u64, u64),
) -> Option<[u8; 32]> {
    // Read v2 cursors emitted before the executable identity migration.
    history_prefix_digest_with_identity(session, task_id, positions, "krypper")
}

fn history_prefix_digest_matches(
    session: &TaskSession,
    task_id: Uuid,
    positions: (u64, u64),
    expected: [u8; 32],
) -> bool {
    history_prefix_digest(session, task_id, positions) == Some(expected)
        || legacy_history_prefix_digest(session, task_id, positions) == Some(expected)
}

fn history_prefix_digest_with_identity(
    session: &TaskSession,
    task_id: Uuid,
    positions: (u64, u64),
    identity: &str,
) -> Option<[u8; 32]> {
    // The checkpoint reader caps the restored source at 1 MiB. Hash only the
    // metadata projection, so private outcome and workspace data stay outside
    // cursor identity as well as outside the event payload.
    let task = session.get_task(task_id)?;
    let lifecycle_count = usize::try_from(positions.0).ok()?;
    let activity_count = usize::try_from(positions.1).ok()?;
    let lifecycle = task.history().get(..lifecycle_count)?;
    let activity = task.activity_history().get(..activity_count)?;

    let mut lifecycle_context = Context::new(&SHA256);
    lifecycle_context.update(identity.as_bytes());
    lifecycle_context.update(b":task-history-cursor:v2:lifecycle\0");
    lifecycle_context.update(&[PAGE_VERSION]);
    lifecycle_context.update(session.id().as_bytes());
    lifecycle_context.update(task_id.as_bytes());
    update_history_digest(
        &mut lifecycle_context,
        lifecycle,
        |record| record.sequence(),
        project_task_lifecycle_event,
    )?;

    let mut activity_context = Context::new(&SHA256);
    activity_context.update(identity.as_bytes());
    activity_context.update(b":task-history-cursor:v2:activity\0");
    activity_context.update(&[PAGE_VERSION]);
    activity_context.update(session.id().as_bytes());
    activity_context.update(task_id.as_bytes());
    update_history_digest(
        &mut activity_context,
        activity,
        |record| record.sequence(),
        project_task_activity_event,
    )?;

    let lifecycle_digest = lifecycle_context.finish();
    let activity_digest = activity_context.finish();
    let mut combined = Context::new(&SHA256);
    combined.update(identity.as_bytes());
    combined.update(b":task-history-cursor:v2\0");
    combined.update(session.id().as_bytes());
    combined.update(task_id.as_bytes());
    combined.update(&positions.0.to_be_bytes());
    combined.update(&positions.1.to_be_bytes());
    combined.update(lifecycle_digest.as_ref());
    combined.update(activity_digest.as_ref());
    let digest = combined.finish();
    digest.as_ref().try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::{
        history_prefix_digest, history_prefix_digest_matches, legacy_history_prefix_digest,
    };
    use crate::task_lifecycle::TaskSession;

    #[test]
    fn saved_v2_cursor_digests_from_both_identities_validate() {
        let mut session = TaskSession::new();
        let task_id = session.create_task("cursor compatibility fixture").id();
        session
            .get_task_mut(task_id)
            .unwrap()
            .create_turn()
            .unwrap();
        let positions = (1, 0);

        let current = history_prefix_digest(&session, task_id, positions).unwrap();
        let previous = legacy_history_prefix_digest(&session, task_id, positions).unwrap();

        assert_ne!(current, previous);
        assert!(history_prefix_digest_matches(
            &session, task_id, positions, current
        ));
        assert!(history_prefix_digest_matches(
            &session, task_id, positions, previous
        ));
        assert!(!history_prefix_digest_matches(
            &session, task_id, positions, [0; 32]
        ));
    }
}

fn update_history_digest<T>(
    context: &mut Context,
    records: &[T],
    sequence: impl Fn(&T) -> u64,
    project: impl Fn(&T) -> StreamEvent,
) -> Option<()> {
    for (index, record) in records.iter().enumerate() {
        let expected = u64::try_from(index).ok()?.checked_add(1)?;
        if sequence(record) != expected {
            return None;
        }
        update_event_digest(context, &project(record))?;
    }
    Some(())
}

fn update_event_digest(context: &mut Context, event: &StreamEvent) -> Option<()> {
    let encoded = serde_json::to_vec(event).ok()?;
    let length = u64::try_from(encoded.len()).ok()?;
    context.update(&length.to_be_bytes());
    context.update(&encoded);
    Some(())
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum CursorErrorCode {
    InvalidCursor,
    ExpiredCursor,
}

#[derive(Serialize)]
struct CursorErrorRecord {
    version: u8,
    #[serde(rename = "type")]
    record_type: &'static str,
    code: CursorErrorCode,
    recovery: &'static str,
}

fn cursor_error(output: &mut dyn Write, json: bool, code: CursorErrorCode) -> io::Result<i32> {
    if json {
        return write_cursor_error_json(output, code);
    }
    let message = match code {
        CursorErrorCode::InvalidCursor => "invalid checkpoint history cursor",
        CursorErrorCode::ExpiredCursor => {
            "cursor expired: acknowledged history changed or is unavailable; start without --after"
        }
    };
    usage_error(output, Some("task-history"), message)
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

pub(super) fn write_cursor_error_json(
    output: &mut dyn Write,
    code: CursorErrorCode,
) -> io::Result<i32> {
    let record = CursorErrorRecord {
        version: 1,
        record_type: "task_history_cursor_error",
        code,
        recovery: "read_without_cursor",
    };
    serde_json::to_writer(&mut *output, &record).map_err(io::Error::other)?;
    writeln!(output)?;
    output.flush()?;
    Ok(2)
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
