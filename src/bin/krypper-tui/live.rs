//! Read-only provider-neutral projection of one caller-owned CLI event pipe.

use crate::capture::{duplicate_input, EventCapture, EventStatus};
use krypper::streaming::JsonlEventReader;
use std::fs::File;
use std::io::{self, BufReader};
use std::num::NonZeroUsize;
use std::ops::Range;
use std::os::unix::fs::FileTypeExt;
use std::task::Poll;
use std::time::{Duration, Instant};

const MAX_FRAME: NonZeroUsize = NonZeroUsize::new(16 * 1024).unwrap();
const POLL_INTERVAL: Duration = Duration::from_millis(40);

pub(super) struct LiveEvents {
    reader: Option<JsonlEventReader<BufReader<File>>>,
    capture: EventCapture,
}

impl LiveEvents {
    pub(super) fn from_fd(fd: i32) -> io::Result<Self> {
        let (file, flags) = duplicate_input(fd)?;
        if !file.metadata()?.file_type().is_fifo()
            || flags & libc::O_ACCMODE != libc::O_RDONLY
            || flags & libc::O_NONBLOCK == 0
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "live events require a caller-owned nonblocking read end of a pipe",
            ));
        }
        Ok(Self {
            reader: Some(JsonlEventReader::new(BufReader::new(file), MAX_FRAME)),
            capture: EventCapture::live(),
        })
    }

    pub(super) fn update(&mut self) -> io::Result<bool> {
        let previous = self.visible_revision();
        let Some(reader) = self.reader.as_mut() else {
            return Ok(false);
        };
        // Bound each drain so input and shutdown still get a chance to run.
        for _ in 0..8 {
            match reader
                .poll_event()
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?
            {
                Poll::Pending => break,
                Poll::Ready(None) => {
                    self.reader = None;
                    break;
                }
                Poll::Ready(Some(envelope)) => {
                    self.capture.apply(envelope)?;
                }
            }
        }
        Ok(previous != self.visible_revision())
    }

    fn visible_revision(&self) -> (EventStatus, usize) {
        // Timeline text only grows. Metadata still goes through the same
        // validation, but it need not repaint when neither field changes.
        (
            self.capture.live_status(self.reader.is_none()),
            self.capture.display_text().map_or(0, str::len),
        )
    }

    pub(super) fn next_poll(&self) -> Option<Instant> {
        self.reader.as_ref().map(|_| Instant::now() + POLL_INTERVAL)
    }

    pub(super) fn reply_finished(&self) -> bool {
        self.capture.live_reply_finished(self.reader.is_none())
    }

    pub(super) fn normalized_tab_offsets(&self) -> &[usize] {
        self.capture.normalized_tab_offsets()
    }

    pub(super) fn reply_ranges(&self) -> &[Range<usize>] {
        self.capture.live_reply_ranges()
    }

    pub(super) fn presentation(&self) -> (&'static str, EventStatus, &str) {
        (
            "Live events (read-only)",
            self.capture.live_status(self.reader.is_none()),
            self.capture
                .display_text()
                .unwrap_or("No reply text received."),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use krypper::streaming::{JsonlSink, StreamEmitter, StreamEvent};
    use std::io::{Seek, SeekFrom, Write};

    #[test]
    fn invalidates_only_visible_changes_and_unknown_eof() {
        let id = uuid::Uuid::new_v4().to_string();
        let mut sink = StreamEmitter::new(JsonlSink::new(Vec::new()));
        for position in 0..8 {
            sink.emit(StreamEvent::ActivityPositionUpdated {
                task_id: id.clone(),
                lifecycle_position: position,
                activity_position: position,
            })
            .unwrap();
        }
        for text in ["reply", "", "", "", "", "", "", ""] {
            sink.emit(StreamEvent::TextDelta {
                item_id: "reply".into(),
                text: text.into(),
            })
            .unwrap();
        }
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&sink.into_inner().into_inner()).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut view = LiveEvents {
            reader: Some(JsonlEventReader::new(BufReader::new(file), MAX_FRAME)),
            capture: EventCapture::live(),
        };

        assert!(!view.update().unwrap());
        assert_eq!(view.presentation().1.label(80), "Waiting for task activity");
        assert!(view.update().unwrap());
        assert_eq!(view.presentation().2, "reply");
        assert!(!view.reply_finished());
        assert!(view.update().unwrap());
        assert!(view.reply_finished());
        assert_eq!(
            view.presentation().1.label(80),
            "Stream ended; outcome unknown"
        );
        assert!(!view.update().unwrap());
        assert!(view.next_poll().is_none());
    }
}
