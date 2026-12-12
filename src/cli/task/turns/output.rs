//! Destination selection and wire serialization for task turn output.

use crate::brain::ModelTokenUsage;
use crate::streaming::{EventSink, JsonlSink, StreamEnvelope, StreamEvent};
use std::io::{self, Write};

pub(super) fn model_usage_diagnostic(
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

pub(in crate::cli::task) struct TaskOutput<'a> {
    stdout: &'a mut dyn Write,
    stderr: &'a mut dyn Write,
    json: bool,
}

impl<'a> TaskOutput<'a> {
    pub(in crate::cli::task) fn new(
        stdout: &'a mut dyn Write,
        stderr: &'a mut dyn Write,
        json: bool,
    ) -> Self {
        Self {
            stdout,
            stderr,
            json,
        }
    }

    pub(in crate::cli::task) fn human(&mut self) -> &mut dyn Write {
        if self.json {
            self.stderr
        } else {
            self.stdout
        }
    }

    pub(super) fn diagnostic(&mut self) -> &mut dyn Write {
        self.stderr
    }

    pub(super) fn events(&mut self) -> &mut dyn Write {
        if self.json {
            self.stdout
        } else {
            self.stderr
        }
    }
}

pub(super) fn write_stream_event(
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

pub(super) fn write_usage_stream_event(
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

pub(super) fn record_output_error(output_error: &mut Option<io::Error>, cause: io::Error) {
    *output_error = Some(match output_error.take() {
        Some(previous) => {
            io::Error::other(format!("{previous}; additional output failure: {cause}"))
        }
        None => cause,
    });
}
