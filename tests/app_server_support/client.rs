//! Client-side verification of one correlated, initialize-only probe reply.

#[path = "../../src/bin/krypper-app-server/wire.rs"]
mod wire;

use krypper::frontend::FRONTEND_PROTOCOL_VERSION;
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
pub(super) struct Initialize {
    pub(super) request_id: u32,
    pub(super) version: u16,
    pub(super) method: &'static str,
    pub(super) optional_capabilities: &'static [&'static str],
}

impl Initialize {
    pub(super) fn encode(&self) -> Vec<u8> {
        let mut frame = Vec::new();
        wire::write_reply(&mut frame, self).expect("serialize bounded test initialize");
        frame
    }
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Rejection {
    FrameTooLarge,
    TruncatedFrame,
    InvalidRequest,
    MethodNotSupported,
    UnsupportedVersion,
    UnsupportedRequiredCapability,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum Reply {
    Ok {
        request_id: u32,
        version: u16,
        capabilities: [String; 0],
    },
    Error {
        request_id: u32,
        code: Rejection,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum HandshakeError {
    InvalidFrame,
    InvalidReply,
    WrongRequest,
    WrongVersion,
    Rejected(Rejection),
}

/// Checks a completed one-shot exchange, not an arbitrary stream or running
/// child. A null ID (valid for an uncorrelatable server error) cannot establish
/// this handshake. Error variants do not retain the raw reply or client values.
pub(super) fn verify_initialize(
    mut stdout: &[u8],
    expected_request_id: u32,
) -> Result<(), HandshakeError> {
    let wire::Frame::Complete(frame) =
        wire::read_request(&mut stdout).map_err(|_| HandshakeError::InvalidFrame)?
    else {
        return Err(HandshakeError::InvalidFrame);
    };
    // Keep one-shot exit and a single response distinct from a session.
    if !stdout.is_empty() {
        return Err(HandshakeError::InvalidFrame);
    }
    let reply =
        serde_json::from_slice::<Reply>(&frame).map_err(|_| HandshakeError::InvalidReply)?;
    match reply {
        Reply::Ok {
            request_id,
            version,
            capabilities: [],
        } => {
            if request_id != expected_request_id {
                return Err(HandshakeError::WrongRequest);
            }
            if version != FRONTEND_PROTOCOL_VERSION {
                return Err(HandshakeError::WrongVersion);
            }
            Ok(())
        }
        Reply::Error { request_id, code } => {
            if request_id != expected_request_id {
                return Err(HandshakeError::WrongRequest);
            }
            Err(HandshakeError::Rejected(code))
        }
    }
}
