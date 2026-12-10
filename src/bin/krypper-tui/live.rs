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
const MAX_EVENTS_PER_DRAIN: usize = 8;
const POLL_INTERVAL: Duration = Duration::from_millis(40);

pub(super) fn readiness_pipe(fd: i32) -> io::Result<File> {
    let (file, flags) = duplicate_input(fd)?;
    if !file.metadata()?.file_type().is_fifo()
        || flags & libc::O_ACCMODE != libc::O_WRONLY
        || flags & libc::O_NONBLOCK == 0
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "viewer readiness requires a caller-owned nonblocking write end of a pipe",
        ));
    }
    Ok(file)
}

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
        for _ in 0..MAX_EVENTS_PER_DRAIN {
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
        self.capture.reply_ranges()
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
    fn native_pipe_keeps_a_ready_burst_bounded_without_losing_the_final_outcome() {
        use std::os::fd::AsRawFd;

        let (read, mut write) = io::pipe().unwrap();
        for fd in [read.as_raw_fd(), write.as_raw_fd()] {
            // SAFETY: both descriptors are owned pipe ends created for this
            // fixture. No other caller can have its flags changed here.
            assert_eq!(
                unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) },
                0
            );
        }
        let mut view = LiveEvents::from_fd(read.as_raw_fd()).unwrap();
        drop(read);

        let count = MAX_EVENTS_PER_DRAIN * 3;
        let fragments: Vec<_> = (0..count).map(|i| format!("{i:02} ")).collect();
        let mut sink = StreamEmitter::new(JsonlSink::new(Vec::new()));
        for fragment in &fragments {
            sink.emit(StreamEvent::TextDelta {
                item_id: "burst".into(),
                text: fragment.clone(),
            })
            .unwrap();
        }
        let id = uuid::Uuid::new_v4().to_string();
        sink.emit(StreamEvent::TaskOutcome {
            task_id: id.clone(),
            turn_id: id,
            outcome: krypper::streaming::TaskInvocationOutcome::Succeeded,
        })
        .unwrap();
        let burst = sink.into_inner().into_inner();
        // The fixture uses a small burst and a nonblocking writer: failure
        // to queue the whole burst cannot hang on a small pipe.
        assert!(burst.len() <= 4096);
        write
            .write_all(&burst)
            .expect("queue the complete bounded fixture burst");

        for end in (MAX_EVENTS_PER_DRAIN..=count).step_by(MAX_EVENTS_PER_DRAIN) {
            assert!(view.update().unwrap());
            let (_, status, text) = view.presentation();
            assert_eq!(text, fragments[..end].concat());
            assert_ne!(status.label(32), "Outcome: succeeded");
            assert!(!view.reply_finished());
        }
        assert!(
            view.update().unwrap(),
            "the last queued event must invalidate"
        );
        assert_eq!(view.presentation().1.label(32), "Outcome: succeeded");
        assert!(view.reply_finished());
        assert!(!view.update().unwrap(), "empty open pipe must not repaint");
        // Model a writer briefly still held elsewhere. Closing the original
        // handle does not by itself make the pipe disconnected.
        let additional_writer = write.try_clone().unwrap();
        drop(write);
        assert!(
            !view.update().unwrap(),
            "a remaining writer must not repaint"
        );
        assert!(
            view.next_poll().is_some(),
            "a writer still holds the pipe open"
        );
        drop(additional_writer);

        // Another concurrently spawned PTY child can briefly inherit a
        // descriptor before exec closes it. Observe EOF without assuming
        // that the very first nonblocking read after drop can see it.
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            assert!(
                !view.update().unwrap(),
                "EOF must not replace an observed outcome"
            );
            if view.next_poll().is_none() {
                break;
            }
            assert!(Instant::now() < deadline, "pipe did not reach EOF");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(view.presentation().1.label(32), "Outcome: succeeded");
        assert!(view.reply_finished());
    }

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
