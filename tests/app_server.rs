mod app_server_support;
#[path = "../examples/app_server_probe/client.rs"]
mod client;

use client::{HandshakeError, Initialize, Rejection};

use serde_json::{json, Value};

fn exchange(input: &[u8], close_stdin: bool) -> Vec<u8> {
    app_server_support::exchange(
        env!("CARGO_BIN_EXE_rejentt-app-server"),
        &[],
        input,
        close_stdin,
    )
}

fn reply(input: &[u8]) -> Value {
    decode_reply(&exchange(input, false))
}

fn decode_reply(output: &[u8]) -> Value {
    assert_eq!(output.iter().filter(|&&byte| byte == b'\n').count(), 1);
    serde_json::from_slice(output).unwrap()
}

#[test]
fn a_valid_initialize_is_correlated_without_advertising_task_access() {
    let request = br#"{"version":1,"request_id":42,"method":"initialize","optional_capabilities":["rejentt.task-history.v1","future.private-marker"]}"#;
    let mut framed = request.to_vec();
    framed.extend_from_slice(b"\n");
    assert_eq!(
        reply(&framed),
        json!({"request_id":42,"status":"ok","version":1,"capabilities":[]})
    );
}

#[test]
fn invalid_versions_methods_and_required_capabilities_fail_without_echo() {
    for (input, code) in [
        ("{\"version\":2,\"request_id\":7,\"method\":\"initialize\"}\n", "unsupported_version"),
        ("{\"version\":1,\"request_id\":7,\"method\":\"private-marker\"}\n", "method_not_supported"),
        ("{\"version\":1,\"request_id\":7,\"method\":\"initialize\",\"required_capabilities\":[\"rejentt.task-snapshot.v1\"]}\n", "unsupported_required_capability"),
    ] {
        assert_eq!(reply(input.as_bytes()), json!({"request_id":7,"status":"error","code":code}));
    }
    assert_eq!(
        reply(b"{\"request_id\":7,\"method\":\"private-marker\"}\n"),
        json!({"request_id":null,"status":"error","code":"invalid_request"})
    );
}

#[test]
fn framing_has_a_hard_bound_and_does_not_accept_partial_eof() {
    assert!(exchange(b"", true).is_empty());
    let request = br#"{"version":1,"request_id":3,"method":"initialize"}"#;
    assert_eq!(
        decode_reply(&exchange(request, true))["code"],
        "truncated_frame"
    );
    let mut boundary = request.to_vec();
    boundary.resize(4096, b' ');
    boundary.push(b'\n');
    assert_eq!(reply(&boundary)["status"], "ok");
    assert_eq!(reply(&vec![b'x'; 4097])["code"], "frame_too_large");
}

#[test]
fn the_probe_dispatches_only_one_frame_per_child() {
    let input = b"{\"version\":1,\"request_id\":1,\"method\":\"initialize\"}\n{\"version\":1,\"request_id\":2,\"method\":\"initialize\"}\n";
    assert_eq!(reply(input)["request_id"], 1);
}

#[test]
fn typed_client_checks_a_real_one_shot_initialize_exchange() {
    let mut request = Initialize {
        request_id: 42,
        version: 1,
        method: "initialize",
        optional_capabilities: &["rejentt.task-history.v1"],
    };
    let mut two_frames = request.encode();
    two_frames.extend_from_slice(&request.encode());
    // Leave stdin open: the actual probe must exit after its single reply.
    assert_eq!(
        client::verify_initialize(exchange(&two_frames, false).as_slice(), 42),
        Ok(())
    );

    request.version = 2;
    assert_eq!(
        client::verify_initialize(exchange(&request.encode(), false).as_slice(), 42),
        Err(HandshakeError::Rejected(Rejection::UnsupportedVersion))
    );
}

#[test]
fn typed_client_rejects_uncorrelated_or_incompatible_replies() {
    for (reply, error) in [
        (
            r#"{"request_id":99,"status":"ok","version":1,"capabilities":[]}"#,
            HandshakeError::WrongRequest,
        ),
        (
            r#"{"request_id":99,"status":"error","code":"unsupported_version"}"#,
            HandshakeError::WrongRequest,
        ),
        (
            r#"{"request_id":42,"status":"ok","version":2,"capabilities":[]}"#,
            HandshakeError::WrongVersion,
        ),
        (
            r#"{"request_id":42,"status":"ok","version":1,"capabilities":["rejentt.task-history.v1"]}"#,
            HandshakeError::InvalidReply,
        ),
        (
            r#"{"request_id":42,"status":"ok","version":1,"capabilities":[],"unexpected":true}"#,
            HandshakeError::InvalidReply,
        ),
        (
            r#"{"request_id":42,"status":"error","code":"future_unknown"}"#,
            HandshakeError::InvalidReply,
        ),
        (
            r#"{"request_id":null,"status":"error","code":"invalid_request"}"#,
            HandshakeError::InvalidReply,
        ),
    ] {
        let framed = format!("{reply}\n");
        assert_eq!(client::verify_initialize(framed.as_bytes(), 42), Err(error));
    }
}

#[test]
fn typed_client_requires_exactly_one_bounded_complete_response() {
    let valid = br#"{"request_id":42,"status":"ok","version":1,"capabilities":[]}"#;
    let extra = [valid.as_slice(), b"\n{}", b"\n"].concat();
    for bytes in [b"".as_slice(), valid.as_slice(), extra.as_slice()] {
        assert_eq!(
            client::verify_initialize(bytes, 42),
            Err(HandshakeError::InvalidFrame)
        );
    }

    let mut boundary = valid.to_vec();
    boundary.resize(4096, b' ');
    boundary.push(b'\n');
    assert_eq!(client::verify_initialize(boundary.as_slice(), 42), Ok(()));
    boundary.insert(4096, b' ');
    assert_eq!(
        client::verify_initialize(boundary.as_slice(), 42),
        Err(HandshakeError::InvalidFrame)
    );
}
