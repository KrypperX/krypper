use serde::Serialize;
use std::io::{self, BufRead, Write};

const MAX_REQUEST_BYTES: usize = 4096;

pub(super) enum Frame {
    Eof,
    Oversized,
    Truncated,
    Complete(Vec<u8>),
}

pub(super) fn read_request(input: impl BufRead) -> io::Result<Frame> {
    // Take at most one byte beyond the payload bound, for its LF or for
    // rejecting an oversized frame without draining the producer.
    let mut bounded = input.take((MAX_REQUEST_BYTES + 1) as u64);
    let mut bytes = Vec::new();
    let count = bounded.read_until(b'\n', &mut bytes)?;
    if count == 0 {
        return Ok(Frame::Eof);
    }
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
        return Ok(Frame::Complete(bytes));
    }
    Ok(if count > MAX_REQUEST_BYTES {
        Frame::Oversized
    } else {
        Frame::Truncated
    })
}

pub(super) fn write_reply(mut output: impl Write, reply: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut output, reply).map_err(io::Error::other)?;
    output.write_all(b"\n")?;
    output.flush()
}
