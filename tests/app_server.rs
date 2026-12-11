mod app_server_support;

use serde_json::{json, Value};

fn exchange(input: &[u8], close_stdin: bool) -> Vec<u8> {
    app_server_support::exchange(
        env!("CARGO_BIN_EXE_krypper-app-server"),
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
    let request = br#"{"version":1,"request_id":42,"method":"initialize","optional_capabilities":["krypper.task-history.v1","future.private-marker"]}"#;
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
        ("{\"version\":1,\"request_id\":7,\"method\":\"initialize\",\"required_capabilities\":[\"krypper.task-snapshot.v1\"]}\n", "unsupported_required_capability"),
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
