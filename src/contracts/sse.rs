/// A complete server-sent event frame, without provider-specific interpretation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SseFrame {
    pub event: Option<String>,
    pub data: String,
}

/// Maximum number of complete SSE frames accepted from one provider response.
/// The byte budget is independent and remains the existing 2 MiB response cap.
pub(crate) const MAX_SSE_FRAME_COUNT: usize = 65_536;
const UTF8_BOM: &[u8] = b"\xef\xbb\xbf";

/// Incremental, bounded SSE framing. Does not execute or authorize model actions.
pub struct SseDecoder {
    pending: Vec<u8>,
    event: Option<String>,
    data: Vec<String>,
    limit: usize,
    frame_bytes: usize,
    completed_frames: usize,
    at_stream_start: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SseDecodeError {
    FrameTooLarge,
    InvalidUtf8,
    TruncatedFrame,
}

impl SseDecoder {
    pub fn new(limit: usize) -> Self {
        Self {
            pending: Vec::new(),
            event: None,
            data: Vec::new(),
            limit,
            frame_bytes: 0,
            completed_frames: 0,
            at_stream_start: true,
        }
    }

    /// Reject an EOF in the middle of an SSE frame instead of silently
    /// treating a partial provider event as a successful stream.
    pub fn finish(&self) -> Result<(), SseDecodeError> {
        let no_pending_line =
            self.pending.is_empty() || (self.at_stream_start && self.pending == UTF8_BOM);
        if no_pending_line && self.data.is_empty() && self.event.is_none() {
            Ok(())
        } else {
            Err(SseDecodeError::TruncatedFrame)
        }
    }

    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseFrame>, SseDecodeError> {
        let mut frames = Vec::new();
        for &byte in chunk {
            if self.frame_bytes >= self.limit {
                self.pending.clear();
                self.data.clear();
                self.event = None;
                self.frame_bytes = 0;
                self.at_stream_start = false;
                return Err(SseDecodeError::FrameTooLarge);
            }
            self.frame_bytes += 1;
            self.pending.push(byte);
            if byte != b'\n' {
                continue;
            }
            let mut line = std::mem::take(&mut self.pending);
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            // The SSE UTF-8 framing rule strips one BOM only at stream start.
            // Keep its bytes charged to the existing raw wire budgets.
            let line = if std::mem::take(&mut self.at_stream_start) {
                line.strip_prefix(UTF8_BOM).unwrap_or(&line)
            } else {
                line.as_slice()
            };
            if line.is_empty() {
                self.frame_bytes = 0;
                self.completed_frames = self.completed_frames.saturating_add(1);
                if !self.data.is_empty() {
                    frames.push(SseFrame {
                        event: self.event.take(),
                        data: std::mem::take(&mut self.data).join("\n"),
                    });
                } else {
                    self.event = None;
                }
                continue;
            }
            let line = match std::str::from_utf8(line) {
                Ok(line) => line,
                Err(_) => {
                    self.pending.clear();
                    self.data.clear();
                    self.event = None;
                    self.frame_bytes = 0;
                    return Err(SseDecodeError::InvalidUtf8);
                }
            };
            // Comment contents are ignored, but use the same UTF-8 validation as other lines.
            if line.starts_with(':') {
                continue;
            }
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "event" => self.event = Some(value.to_owned()),
                "data" => self.data.push(value.to_owned()),
                _ => {}
            }
        }
        Ok(frames)
    }

    fn completed_frames(&self) -> usize {
        self.completed_frames
    }
}

/// Read SSE frames directly from a streaming HTTP response body or any reader.
///
/// Frames are delivered synchronously as they are decoded; the entire response
/// is never buffered. A callback completes before later frames from the same
/// bounded read are parsed and before the next reader call. A slow callback
/// therefore applies backpressure, although that read may already contain
/// later frames. Cancellation checks run outside callback invocations and
/// cannot interrupt a callback blocked on downstream delivery.
/// `max_stream_bytes` limits both an individual frame and the complete
/// response body. At most 65,536 complete frames, including empty and heartbeat
/// frames, are accepted. A callback error stops consumption, including when
/// downstream delivery fails or the consumer disconnects; a slow callback
/// that succeeds only delays later parsing and reads. Callers must validate
/// provider-specific event payloads before using them for model decisions.
pub fn consume_sse<R, F, E>(
    reader: &mut R,
    max_stream_bytes: usize,
    on_frame: F,
) -> Result<(), SseReadError<E>>
where
    R: std::io::Read + ?Sized,
    F: FnMut(SseFrame) -> Result<(), E>,
{
    consume_sse_with_cancel_error(reader, max_stream_bytes, || None, on_frame)
}

fn consume_sse_with_cancel_error<R, F, E, C>(
    reader: &mut R,
    max_stream_bytes: usize,
    mut cancellation_error: C,
    mut on_frame: F,
) -> Result<(), SseReadError<E>>
where
    R: std::io::Read + ?Sized,
    F: FnMut(SseFrame) -> Result<(), E>,
    C: FnMut() -> Option<E>,
{
    let mut decoder = SseDecoder::new(max_stream_bytes);
    let mut buffer = [0u8; 4096];
    let mut total_bytes = 0usize;
    loop {
        if let Some(error) = cancellation_error() {
            return Err(SseReadError::Consumer(error));
        }
        let read_limit = max_stream_bytes
            .saturating_sub(total_bytes)
            .saturating_add(1)
            .min(buffer.len());
        let count = match reader.read(&mut buffer[..read_limit]) {
            Ok(count) => count,
            Err(error) => {
                if let Some(error) = cancellation_error() {
                    return Err(SseReadError::Consumer(error));
                }
                return Err(SseReadError::Io(error));
            }
        };
        if count == 0 {
            return decoder.finish().map_err(SseReadError::Decode);
        }
        total_bytes = total_bytes.saturating_add(count);
        if total_bytes > max_stream_bytes {
            return Err(SseReadError::StreamTooLarge);
        }
        // Dispatch a completed frame before parsing later lines from the same
        // read. A corrupt successor must not hide a valid prefix or preempt
        // consumer cancellation merely because the transport coalesced reads.
        for line in buffer[..count].split_inclusive(|byte| *byte == b'\n') {
            if let Some(error) = cancellation_error() {
                return Err(SseReadError::Consumer(error));
            }
            let frames = decoder.push(line).map_err(SseReadError::Decode)?;
            if decoder.completed_frames() > MAX_SSE_FRAME_COUNT {
                return Err(SseReadError::TooManyFrames);
            }
            for frame in frames {
                if let Some(error) = cancellation_error() {
                    return Err(SseReadError::Consumer(error));
                }
                on_frame(frame).map_err(SseReadError::Consumer)?;
            }
        }
    }
}

#[derive(Debug)]
pub enum SseReadError<E> {
    Io(std::io::Error),
    Decode(SseDecodeError),
    StreamTooLarge,
    TooManyFrames,
    Consumer(E),
}

pub(crate) enum CancellableSseReadError<E> {
    Cancelled,
    Read(SseReadError<E>),
}

pub(crate) fn consume_sse_cancellable<R, F, E>(
    reader: &mut R,
    max_stream_bytes: usize,
    cancellation: &std::sync::atomic::AtomicBool,
    mut on_frame: F,
) -> Result<(), CancellableSseReadError<E>>
where
    R: std::io::Read + ?Sized,
    F: FnMut(SseFrame) -> Result<(), E>,
{
    enum CallbackOrCancellation<E> {
        Cancelled,
        Callback(E),
    }

    match consume_sse_with_cancel_error(
        reader,
        max_stream_bytes,
        || {
            crate::contracts::goal_turn::task_cancellation_requested(Some(cancellation))
                .then_some(CallbackOrCancellation::Cancelled)
        },
        |frame| on_frame(frame).map_err(CallbackOrCancellation::Callback),
    ) {
        Ok(()) => Ok(()),
        Err(SseReadError::Consumer(CallbackOrCancellation::Cancelled)) => {
            Err(CancellableSseReadError::Cancelled)
        }
        Err(SseReadError::Consumer(CallbackOrCancellation::Callback(error))) => {
            Err(CancellableSseReadError::Read(SseReadError::Consumer(error)))
        }
        Err(SseReadError::Io(error)) => Err(CancellableSseReadError::Read(SseReadError::Io(error))),
        Err(SseReadError::Decode(error)) => {
            Err(CancellableSseReadError::Read(SseReadError::Decode(error)))
        }
        Err(SseReadError::StreamTooLarge) => {
            Err(CancellableSseReadError::Read(SseReadError::StreamTooLarge))
        }
        Err(SseReadError::TooManyFrames) => {
            Err(CancellableSseReadError::Read(SseReadError::TooManyFrames))
        }
    }
}

pub(crate) fn consume_sse_with_optional_cancellation<R, F, E>(
    reader: &mut R,
    max_stream_bytes: usize,
    cancellation: Option<&std::sync::atomic::AtomicBool>,
    on_frame: F,
) -> Result<(), CancellableSseReadError<E>>
where
    R: std::io::Read + ?Sized,
    F: FnMut(SseFrame) -> Result<(), E>,
{
    match cancellation {
        Some(cancellation) => {
            consume_sse_cancellable(reader, max_stream_bytes, cancellation, on_frame)
        }
        None => {
            consume_sse(reader, max_stream_bytes, on_frame).map_err(CancellableSseReadError::Read)
        }
    }
}
