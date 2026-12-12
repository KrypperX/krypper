mod initialization;
mod protocol;
mod wire;

use protocol::{ErrorCode, Reply};
use std::io;
use std::process::ExitCode;

fn main() -> ExitCode {
    entry()
}

pub fn entry() -> ExitCode {
    if std::env::args_os().len() != 1 {
        eprintln!("App Server handshake probe accepts no command-line arguments");
        return ExitCode::FAILURE;
    }
    match exchange(io::stdin().lock(), io::stdout().lock()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => {
            eprintln!("App Server handshake I/O failed");
            ExitCode::FAILURE
        }
    }
}

fn exchange(input: impl io::BufRead, output: impl io::Write) -> io::Result<()> {
    let reply = match wire::read_request(input)? {
        wire::Frame::Eof => return Ok(()),
        wire::Frame::Oversized => Reply::error(None, ErrorCode::FrameTooLarge),
        wire::Frame::Truncated => Reply::error(None, ErrorCode::TruncatedFrame),
        wire::Frame::Complete(bytes) => protocol::initialize(&bytes),
    };
    wire::write_reply(output, &reply)
}
