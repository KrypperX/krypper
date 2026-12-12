use super::events::{StreamEnvelope, STREAM_ENVELOPE_VERSION};
use std::fmt;
use std::io::{self, BufRead, Read};
use std::num::NonZeroUsize;
use std::task::Poll;

/// Incremental reader of a single, existing Rejentt JSONL invocation stream.
///
/// The host chooses the source and record budget. Framing and sequence checks
/// are presentation safeguards, not authentication or task authority. No data
/// is replayed. EOF is not proof of a successful task or any other outcome.
pub struct JsonlEventReader<R> {
    source: R,
    max_frame_bytes: NonZeroUsize,
    frame: Vec<u8>,
    next_sequence: u64,
    failed: bool,
}

#[derive(Debug)]
#[non_exhaustive]
pub enum JsonlEventReadError {
    Io(io::Error),
    FrameTooLarge,
    IncompleteFrame,
    InvalidEnvelope,
    UnsupportedVersion,
    UnexpectedSequence,
    StreamTerminated,
}

impl fmt::Display for JsonlEventReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Io(_) => "could not read the event stream",
            Self::FrameTooLarge => "event record exceeds its byte budget",
            Self::IncompleteFrame => "event record has no final newline",
            Self::InvalidEnvelope => "invalid event record",
            Self::UnsupportedVersion => "unsupported event envelope version",
            Self::UnexpectedSequence => "unexpected event envelope sequence",
            Self::StreamTerminated => "event stream stopped after a read error",
        })
    }
}

impl std::error::Error for JsonlEventReadError {}

impl<R: BufRead> JsonlEventReader<R> {
    /// The maximum includes the final newline. Expected sequence starts at 1
    /// for each newly constructed reader, including after a separate resume.
    pub fn new(source: R, max_frame_bytes: NonZeroUsize) -> Self {
        Self {
            source,
            max_frame_bytes,
            frame: Vec::new(),
            next_sequence: 1,
            failed: false,
        }
    }

    /// Read at most one event, or return `None` at EOF between records.
    ///
    /// This is blocking like the underlying reader; hosts own timeouts and
    /// cancellation. After an error the reader will not attempt to skip the
    /// frame or guess the next event boundary.
    pub fn next_event(&mut self) -> Result<Option<StreamEnvelope>, JsonlEventReadError> {
        self.advance(false).map(|state| match state {
            Poll::Ready(event) => event,
            Poll::Pending => unreachable!("blocking reads do not return pending"),
        })
    }

    /// Poll one event from a source the caller configured as nonblocking.
    /// WouldBlock retains a partial frame under the same byte limit. This
    /// does not register a waker; the host decides when to poll again. EOF
    /// and any other error have the same meanings as in `next_event`.
    pub fn poll_event(&mut self) -> Result<Poll<Option<StreamEnvelope>>, JsonlEventReadError> {
        self.advance(true)
    }

    fn advance(
        &mut self,
        nonblocking: bool,
    ) -> Result<Poll<Option<StreamEnvelope>>, JsonlEventReadError> {
        if self.failed {
            return Err(JsonlEventReadError::StreamTerminated);
        }
        let result = self.read_frame(nonblocking);
        self.failed = result.is_err();
        result
    }

    fn read_frame(
        &mut self,
        nonblocking: bool,
    ) -> Result<Poll<Option<StreamEnvelope>>, JsonlEventReadError> {
        let limit = self.max_frame_bytes.get();
        let probe = u64::try_from(limit.saturating_sub(self.frame.len()))
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        let read = self
            .source
            .by_ref()
            .take(probe)
            .read_until(b'\n', &mut self.frame);
        match read {
            Err(e) if nonblocking && e.kind() == io::ErrorKind::WouldBlock => {
                return if self.frame.len() >= limit {
                    Err(JsonlEventReadError::FrameTooLarge)
                } else {
                    Ok(Poll::Pending)
                };
            }
            Err(e) => return Err(JsonlEventReadError::Io(e)),
            Ok(_) => {}
        }
        if self.frame.is_empty() {
            return Ok(Poll::Ready(None));
        }
        if self.frame.len() > limit {
            return Err(JsonlEventReadError::FrameTooLarge);
        }
        if self.frame.last() != Some(&b'\n') {
            return Err(JsonlEventReadError::IncompleteFrame);
        }
        let event: StreamEnvelope = serde_json::from_slice(&self.frame)
            .map_err(|_| JsonlEventReadError::InvalidEnvelope)?;
        if event.version != STREAM_ENVELOPE_VERSION {
            return Err(JsonlEventReadError::UnsupportedVersion);
        }
        if event.sequence != self.next_sequence {
            return Err(JsonlEventReadError::UnexpectedSequence);
        }
        self.next_sequence = self
            .next_sequence
            .checked_add(1)
            .ok_or(JsonlEventReadError::UnexpectedSequence)?;
        self.frame.clear();
        Ok(Poll::Ready(Some(event)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::streaming::{JsonlSink, StreamEmitter, StreamEvent};

    fn sample() -> Vec<u8> {
        let mut emitter = StreamEmitter::new(JsonlSink::new(Vec::new()));
        for text in ["first", "second"] {
            emitter
                .emit(StreamEvent::TextDelta {
                    item_id: "item".into(),
                    text: text.into(),
                })
                .unwrap();
        }
        emitter.into_inner().into_inner()
    }

    #[test]
    fn reads_one_record_at_a_time_with_exact_budget_and_stream_local_sequence() {
        let bytes = sample();
        let budget = bytes
            .split_inclusive(|byte| *byte == b'\n')
            .map(|line| line.len())
            .max()
            .unwrap();
        let mut reader = JsonlEventReader::new(
            io::BufReader::with_capacity(2, bytes.as_slice()),
            NonZeroUsize::new(budget).unwrap(),
        );
        for (sequence, text) in [(1, "first"), (2, "second")] {
            let event = reader.next_event().unwrap().unwrap();
            assert_eq!(event.sequence, sequence);
            assert_eq!(
                event.event,
                StreamEvent::TextDelta {
                    item_id: "item".into(),
                    text: text.into()
                }
            );
        }
        assert!(reader.next_event().unwrap().is_none());
    }

    #[test]
    fn refuses_an_oversized_frame_without_drain_or_recovery() {
        let bytes = sample().repeat(16);
        let mut reader = JsonlEventReader::new(bytes.as_slice(), NonZeroUsize::new(10).unwrap());
        assert!(matches!(
            reader.next_event(),
            Err(JsonlEventReadError::FrameTooLarge)
        ));
        assert_eq!(reader.frame.len(), 11);
        assert_eq!(reader.source.len(), bytes.len() - 11);
        assert!(matches!(
            reader.next_event(),
            Err(JsonlEventReadError::StreamTerminated)
        ));
    }

    #[test]
    fn rejects_truncated_malformed_wrong_version_and_sequence_without_exposing_payload() {
        let valid = sample();
        let one = valid.split_inclusive(|byte| *byte == b'\n').next().unwrap();
        let bad_version = String::from_utf8_lossy(one).replace("\"version\":1", "\"version\":2");
        let gap = String::from_utf8_lossy(one).replace("\"sequence\":1", "\"sequence\":7");
        let budget = NonZeroUsize::new(1024).unwrap();
        assert!(matches!(
            JsonlEventReader::new(&one[..one.len() - 1], budget).next_event(),
            Err(JsonlEventReadError::IncompleteFrame)
        ));
        let error = JsonlEventReader::new(b"PRIVATE_INPUT\n".as_slice(), budget)
            .next_event()
            .unwrap_err();
        assert!(matches!(error, JsonlEventReadError::InvalidEnvelope));
        assert!(!error.to_string().contains("PRIVATE_INPUT"));
        assert!(matches!(
            JsonlEventReader::new(bad_version.as_bytes(), budget).next_event(),
            Err(JsonlEventReadError::UnsupportedVersion)
        ));
        assert!(matches!(
            JsonlEventReader::new(gap.as_bytes(), budget).next_event(),
            Err(JsonlEventReadError::UnexpectedSequence)
        ));
        let duplicate = [one, one].concat();
        let mut reader = JsonlEventReader::new(duplicate.as_slice(), budget);
        assert_eq!(reader.next_event().unwrap().unwrap().sequence, 1);
        assert!(matches!(
            reader.next_event(),
            Err(JsonlEventReadError::UnexpectedSequence)
        ));
    }
    struct AvailableSource<'a> {
        bytes: &'a [u8],
        available: usize,
        ended: bool,
    }

    impl Read for AvailableSource<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let ready = self.fill_buf()?;
            let count = buffer.len().min(ready.len());
            buffer[..count].copy_from_slice(&ready[..count]);
            self.consume(count);
            Ok(count)
        }
    }

    impl BufRead for AvailableSource<'_> {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            if self.available == 0 && !self.ended {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            Ok(&self.bytes[..self.available])
        }

        fn consume(&mut self, count: usize) {
            self.bytes = &self.bytes[count..];
            self.available -= count;
        }
    }

    #[test]
    fn nonblocking_reader_keeps_split_records_and_sequence_across_idle_polls() {
        let bytes = sample();
        let source = AvailableSource {
            bytes: &bytes,
            available: 5,
            ended: false,
        };
        let mut reader = JsonlEventReader::new(source, NonZeroUsize::new(4096).unwrap());
        assert!(reader.poll_event().unwrap().is_pending());
        assert!(reader.poll_event().unwrap().is_pending());
        assert_eq!(&reader.frame, &bytes[..5]);
        reader.source.available = reader.source.bytes.len();
        for sequence in [1, 2] {
            let Poll::Ready(Some(event)) = reader.poll_event().unwrap() else {
                panic!("complete frame expected");
            };
            assert_eq!(event.sequence, sequence);
        }
        assert!(reader.poll_event().unwrap().is_pending());
        reader.source.ended = true;
        assert!(matches!(reader.poll_event().unwrap(), Poll::Ready(None)));
    }

    #[test]
    fn nonblocking_reader_rejects_partial_eof_and_exhausted_budget() {
        let bytes = b"{not a complete frame";
        let source = || AvailableSource {
            bytes,
            available: 4,
            ended: false,
        };
        let mut reader = JsonlEventReader::new(source(), NonZeroUsize::new(5).unwrap());
        assert!(reader.poll_event().unwrap().is_pending());
        reader.source.available = 1;
        assert!(matches!(
            reader.poll_event(),
            Err(JsonlEventReadError::FrameTooLarge)
        ));
        assert!(matches!(
            reader.poll_event(),
            Err(JsonlEventReadError::StreamTerminated)
        ));

        let mut reader = JsonlEventReader::new(source(), NonZeroUsize::new(4096).unwrap());
        assert!(reader.poll_event().unwrap().is_pending());
        reader.source.ended = true;
        assert!(matches!(
            reader.poll_event(),
            Err(JsonlEventReadError::IncompleteFrame)
        ));
        assert!(matches!(
            reader.poll_event(),
            Err(JsonlEventReadError::StreamTerminated)
        ));
    }

    #[test]
    fn stops_reading_after_an_io_error_consumes_part_of_a_frame() {
        struct InterruptedSource<'a> {
            remaining: &'a [u8],
            before_error: usize,
            errored: bool,
            read_after_error: bool,
        }

        impl Read for InterruptedSource<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                let available = self.fill_buf()?;
                let count = buffer.len().min(available.len());
                buffer[..count].copy_from_slice(&available[..count]);
                self.consume(count);
                Ok(count)
            }
        }

        impl BufRead for InterruptedSource<'_> {
            fn fill_buf(&mut self) -> io::Result<&[u8]> {
                if self.errored {
                    self.read_after_error = true;
                    return Ok(self.remaining);
                }
                if self.before_error == 0 {
                    self.errored = true;
                    return Err(io::ErrorKind::ConnectionReset.into());
                }
                Ok(&self.remaining[..self.before_error.min(self.remaining.len())])
            }

            fn consume(&mut self, count: usize) {
                self.remaining = &self.remaining[count..];
                self.before_error = self.before_error.saturating_sub(count);
            }
        }

        let partial = b"{\"version\":";
        let valid = sample();
        let bytes = [partial.as_slice(), &valid].concat();
        let source = InterruptedSource {
            remaining: &bytes,
            before_error: partial.len(),
            errored: false,
            read_after_error: false,
        };
        let mut reader = JsonlEventReader::new(source, NonZeroUsize::new(1024).unwrap());
        let error = reader.next_event().unwrap_err();
        assert!(
            matches!(error, JsonlEventReadError::Io(cause) if cause.kind() == io::ErrorKind::ConnectionReset)
        );
        assert_eq!(reader.frame, partial);
        assert_eq!(reader.source.remaining, valid);
        assert!(matches!(
            reader.next_event(),
            Err(JsonlEventReadError::StreamTerminated)
        ));
        assert!(!reader.source.read_after_error);
        assert_eq!(reader.source.remaining, valid);
    }
}
